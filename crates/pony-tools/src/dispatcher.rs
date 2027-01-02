//! Governed tool dispatcher (PA-076 phase 3, tasks 3.1-3.3).
//!
//! `GovernedDispatcher` is the single governed execution entry. Every top-level and composite
//! child invocation walks the same fixed pipeline, in order:
//!
//!   1. origin authorization + exposure (model origins are bound to the current `TurnToolView`;
//!      internal descriptors are reachable only through a bounded `ChildDispatch`);
//!   2. raw schema validation of the incoming arguments;
//!   3. mutable pre-dispatch hooks (may rewrite arguments, never identity/origin);
//!   4. final validation/normalization plus the permission/sandbox decision
//!      (`allow` / `deny` / `approval_required` / `waiting_host`) with a recorded
//!      `decision_source`;
//!   5. atomic budget reservation (calls / concurrency / bytes / deadline / cancellation);
//!   6. handler execution (primitive handler, or composite handler with a restricted
//!      `ChildDispatch`);
//!   7. control outcome: `approval_required` / `waiting_host` persist a `PendingControlRequest`
//!      and return `ToolOutcome::pending(...)`; execution status and control outcome stay
//!      orthogonal;
//!   8. exactly-once lifecycle record per invocation (top-level and each child), decoupled from
//!      Tauri through the `DispatchLifecycleObserver` port.
//!
//! Everything fails closed: unknown descriptors, unauthorized origins, denied permissions,
//! exhausted budgets, and missing handlers produce structured error outcomes rather than panics.

use pony_storage::ask_persistence::{AskPersistenceStore, PersistedAsk};
use pony_protocol::budget::{BudgetLedger, CancellationToken, DispatchBudgetConfig};
use crate::child_dispatch::{
    check_budget_gates, is_child_cancelled, ChildDispatch, ChildDispatchContext,
    ChildDispatchRequest, ChildDispatchRunner, PreflightedChild,
};
use crate::tool_runtime::{
    InvocationOrigin, PendingControlRequest, PendingControlRequestKind, PendingControlRequestState,
    PrimitiveToolHandler, PrimitiveToolHandlerRequest, RuntimeClock, SandboxAvailability,
    SandboxBackend, SandboxRequest, ToolDispatcher, ToolDispatchRequest, TurnToolView,
};
use crate::tools::{
    ToolControlKind, ToolControlOutcome, ToolDescriptor, ToolExecutionStatus, ToolExposure,
    ToolKind, ToolOutcome, ToolPermissionScope, ToolRegistrySnapshot, ToolResult,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

// ─────────────────────────────────────────────────────────────────────────────────────────────
/// O4：`TurnKind` 再导出（定义在 [`crate::turn_kind`]，拆出去只为守住本文件规模棘轮）。
pub use crate::turn_kind::TurnKind;

// Invocation context
// ─────────────────────────────────────────────────────────────────────────────────────────────

/// Session/run/turn/workspace facts bound to one governed invocation (all optional; `acp_permission` is a same-process handle, never serialized ⇒ `None` means `acp_delegate` fail-closed).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<String>,
    /// Whether an interactive host is currently available to answer control requests. When
    /// false, `approval_required` / `waiting_host` decisions fail closed with
    /// `interaction_unavailable` instead of persisting a pending request.
    #[serde(default = "default_host_control_available")]
    pub host_control_available: bool,
    /// 前端传入的授权模式：read_only | workspace_write | full_access
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_authorization_mode: Option<String>,
    /// wave-62 C2：本 turn 的取消令牌（运行时**句柄**，不进线缆 ⇒ `#[serde(skip)]`）。
    ///
    /// `Some` ⇒ dispatcher 闸门必须观测它（turn 被 stop ⇒ 本次调用 fail-closed 为
    /// `Cancelled`，沿用既有错误词表）；`None` ⇒ 行为与此前完全一致（向后兼容）。
    #[serde(skip)]
    pub turn_cancellation: Option<Arc<pony_protocol::budget::CancellationToken>>,
    /// 运行中轮内插队（mid-turn steer）信号：长耗时命令观测到后立刻转为后台 job。
    #[serde(skip)]
    pub steer_signal: Option<Arc<std::sync::atomic::AtomicBool>>,
    #[serde(skip)] pub acp_permission: Option<Arc<dyn pony_protocol::acp_protocol::PermissionHandler>>,
    /// O4：本轮结构化权威类别（goal 元工具授权的唯一真值源，语义见 [`TurnKind`]）。
    /// 缺省 `DirectHuman`，与旧 `is_direct_human: true` 等价。
    #[serde(default)]
    pub turn_kind: crate::turn_kind::TurnKind,
    /// 子智能体/队友工作区写域白名单（`None` = 继承父工作区全写权限；`Some([])` = 严格只读；
    /// `Some([...])` = 仅允许写入匹配工作区相对路径组件前缀的文件 + 受控 `.tmp`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_write_scopes: Option<Vec<String>>,
    /// 阶段 ③：为子智能体子进程开启敏感环境变量清洗（过滤 API Key / PAT / 云凭据）。
    #[serde(default)]
    pub sanitize_env: bool,
    /// Agent Harness 运行模式（缺省 `Standard`）。
    #[serde(default)]
    pub harness_mode: pony_protocol::harness_mode::HarnessMode,
    /// 当前 provider 视觉输入能力（仅同进程运行态，不进线缆）。
    #[serde(skip)]
    pub vision_input_support: pony_protocol::harness_mode::VisionInputSupport,
    /// Wave 1a：统一执行策略契约（线缆可选，缺省 None 向后兼容）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_policy: Option<pony_protocol::execution_policy::ExecutionPolicy>,
}

fn default_host_control_available() -> bool {
    true
}

impl Default for DispatchContext {
    fn default() -> Self {
        Self {
            session_id: None,
            run_id: None,
            turn_id: None,
            workspace_root: None,
            host_control_available: true,
            tool_authorization_mode: None,
            turn_cancellation: None, steer_signal: None, acp_permission: None,
            turn_kind: crate::turn_kind::TurnKind::DirectHuman,
            allowed_write_scopes: None,
            sanitize_env: false,
            harness_mode: pony_protocol::harness_mode::HarnessMode::Standard,
            vision_input_support: pony_protocol::harness_mode::VisionInputSupport::Unsupported,
            execution_policy: None,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────────────────────
// Permission decisions
// ─────────────────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionVerdict {
    Allow,
    Deny,
    ApprovalRequired,
    WaitingHost,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionDecision {
    pub verdict: PermissionVerdict,
    /// Provenance of the decision (for example `descriptor_declaration` or the name of a
    /// registered `ToolPolicyEvaluator`).
    pub decision_source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Per-invocation policy evaluator. The default implementation derives the decision from the
/// descriptor's typed `ToolPermissionDeclaration`; the runtime may register its own evaluator
/// (for example one that consults a host capability registry).
pub trait ToolPolicyEvaluator: Send + Sync {
    fn evaluate(
        &self,
        descriptor: &ToolDescriptor,
        origin: &InvocationOrigin,
        final_arguments: &Value,
    ) -> PermissionDecision;

    /// Context-aware evaluation (W36 / PA-138 public seam): the dispatcher calls this entry so a
    /// policy can key decisions on runtime-injected facts (`DispatchContext::session_id` and
    /// friends) instead of model-controlled tool arguments. The default delegates to the
    /// context-free [`Self::evaluate`], keeping every existing evaluator backward compatible.
    fn evaluate_with_context(
        &self,
        descriptor: &ToolDescriptor,
        origin: &InvocationOrigin,
        final_arguments: &Value,
        _context: &DispatchContext,
    ) -> PermissionDecision {
        self.evaluate(descriptor, origin, final_arguments)
    }
}

/// Default policy evaluator: `host_mediated` -> `waiting_host`, else `requires_approval` ->
/// `approval_required`, else — conservatively — a descriptor that declares a write/execute scope
/// is still `approval_required` unless a host registers a more specific evaluator. Only
/// read/discovery scopes default to `allow`. Unknown permission scopes cannot appear in the typed
/// `BTreeSet<ToolPermissionScope>`, so every scope is recognized by construction.
#[derive(Clone, Debug, Default)]
pub struct DescriptorPolicyEvaluator;

impl ToolPolicyEvaluator for DescriptorPolicyEvaluator {
    fn evaluate(
        &self,
        descriptor: &ToolDescriptor,
        _origin: &InvocationOrigin,
        _final_arguments: &Value,
    ) -> PermissionDecision {
        let declaration = &descriptor.permission_declaration;
        let verdict = if declaration.host_mediated {
            PermissionVerdict::WaitingHost
        } else if declaration.requires_approval {
            PermissionVerdict::ApprovalRequired
        } else if declaration.scopes.iter().any(|scope| {
            matches!(
                scope,
                ToolPermissionScope::WorkspaceWrite | ToolPermissionScope::WorkspaceExecute
            )
        }) {
            // Fail-closed default (phase-3 security review P1-2): a builtin that declares a
            // write/execute scope must not silently run with verdict Allow just because the
            // declaration's `requires_approval` flag is unset. The runtime-switch milestone
            // registers a real policy evaluator with accurate approval UX; until then this
            // default lifts such invocations to approval-required.
            PermissionVerdict::ApprovalRequired
        } else {
            PermissionVerdict::Allow
        };
        let conservative_lift = verdict == PermissionVerdict::ApprovalRequired
            && !declaration.requires_approval
            && !declaration.host_mediated;
        PermissionDecision {
            verdict,
            decision_source: "descriptor_declaration".to_string(),
            reason: conservative_lift.then(|| {
                "write/execute scope requires approval under the conservative default evaluator"
                    .to_string()
            }),
        }
    }
}

/// Conservative composite permission aggregation (design.md Decision 4). A composite's effective
/// permission surface is the union of its children's declared scopes plus the strongest
/// approval/host requirement among them. Every child's individual decision is preserved as
/// evidence so a parent summary never replaces per-child authorization at execution time: each
/// child is still authorized against its own final arguments by the dispatcher.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompositePermissionSummary {
    /// Union of every child scope plus any scope the composite declares itself.
    #[serde(default)]
    pub scopes: BTreeSet<ToolPermissionScope>,
    /// `true` when any child requires approval (or the composite declares it).
    pub requires_approval: bool,
    /// `true` when any child is host-mediated (or the composite declares it).
    pub host_mediated: bool,
    /// Per-child decision evidence, preserved in dispatch order.
    #[serde(default)]
    pub child_decisions: Vec<PermissionDecision>,
}

/// Aggregate child permission declarations/decisions conservatively. Scopes are unioned; if any
/// child's decision is `ApprovalRequired` the aggregate requires approval, and if any child is
/// `WaitingHost` the aggregate is host-mediated. Denied/allow children do not weaken the
/// aggregate. Child decisions are always preserved as evidence.
pub fn aggregate_composite_permission(
    declared_scopes: impl IntoIterator<Item = ToolPermissionScope>,
    decisions: &[PermissionDecision],
) -> CompositePermissionSummary {
    let mut summary = CompositePermissionSummary {
        scopes: declared_scopes.into_iter().collect(),
        requires_approval: false,
        host_mediated: false,
        child_decisions: decisions.to_vec(),
    };
    for decision in decisions {
        match decision.verdict {
            PermissionVerdict::ApprovalRequired => summary.requires_approval = true,
            PermissionVerdict::WaitingHost => summary.host_mediated = true,
            PermissionVerdict::Deny | PermissionVerdict::Allow => {}
        }
    }
    summary
}

// ─────────────────────────────────────────────────────────────────────────────────────────────
// Mutable pre-dispatch hooks
// ─────────────────────────────────────────────────────────────────────────────────────────────

/// A mutable pre-dispatch hook. It may rewrite the invocation arguments, but the signature makes
/// it impossible to change the descriptor identity or the invocation origin.
pub trait PreDispatchHook: Send + Sync {
    fn rewrite(
        &self,
        descriptor_id: &str,
        origin: &InvocationOrigin,
        call_id: &str,
        arguments: Value,
    ) -> Result<Value, String>;
}

// ─────────────────────────────────────────────────────────────────────────────────────────────
// Composite handlers
// ─────────────────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompositeToolHandlerRequest {
    pub descriptor_id: String,
    pub call_id: String,
    pub arguments: Value,
}

/// A composite handler implements domain behavior by orchestrating children through the bounded
/// `ChildDispatch`. It cannot reach the full dispatcher, the `ToolRouter`, or other handlers'
/// private methods.
pub trait CompositeToolHandler: Send + Sync {
    fn execute(
        &self,
        request: &CompositeToolHandlerRequest,
        children: &ChildDispatch,
    ) -> Result<Value, String>;
}

// ─────────────────────────────────────────────────────────────────────────────────────────────
// Lifecycle observability
// ─────────────────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchLifecyclePhase {
    Completed,
    Failed,
    Cancelled,
    ControlPending,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchLifecycleRecord {
    pub descriptor_id: String,
    pub call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_call_id: Option<String>,
    pub origin: InvocationOrigin,
    pub depth: u32,
    pub phase: DispatchLifecyclePhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<PermissionVerdict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_status: Option<ToolExecutionStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_outcome: Option<ToolControlOutcome>,
    #[serde(default)]
    pub final_args_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    pub elapsed_ms: u64,
}

/// Exactly-once lifecycle observer port. The dispatcher emits exactly one record per top-level
/// invocation and one per child invocation; the runtime must not re-emit the same layer.
pub trait DispatchLifecycleObserver: Send + Sync {
    fn record(&self, event: &DispatchLifecycleRecord);
}

// ─────────────────────────────────────────────────────────────────────────────────────────────
// Control request authorization
// ─────────────────────────────────────────────────────────────────────────────────────────────

/// Facts a host/runtime must present to answer, approve, or cancel a `PendingControlRequest`.
/// All consumption paths use compare-and-swap semantics on session/version/nonce/expiry and
/// reject replay, expiry, cross-session, descriptor, and source-version mismatches.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlRequestAuthorization {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub expected_version: u64,
    pub nonce: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_descriptor_snapshot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_descriptor_id: Option<String>,
    /// Optional final-arguments digest (design.md Decision 5). When present it must match the
    /// digest the pending request was bound to, so a resumed call can never diverge from what
    /// was authorized. Optional so existing approval flows stay backward compatible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_final_args_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_policy_digest: Option<String>,
    /// Optional answer payload, used only by `answer_control_request`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlRequestConsumed {
    pub request: PendingControlRequest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<Value>,
}

// ─────────────────────────────────────────────────────────────────────────────────────────────
// Dispatch errors
// ─────────────────────────────────────────────────────────────────────────────────────────────

/// Structured fail-closed dispatch error. `cancelled == true` maps to a `Cancelled` execution
/// status; everything else maps to `Error` with a structured `error.code`. The code is a `String`
/// so arbitrary structured codes from bridged legacy handlers (e.g. `not_found`,
/// `path_outside_workspace`) survive instead of collapsing to `handler_error`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchError {
    pub code: String,
    pub message: String,
    pub cancelled: bool,
    /// Optional structured JSON payload produced by a bridged handler (e.g. `Run` returning
    /// `non_zero_exit` with `stdout`/`stderr`/`exitCode`). Preserved verbatim by `into_outcome`
    /// so models can inspect real command diagnostics instead of only a bare error message.
    pub structured_output: Option<String>,
}

impl DispatchError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            cancelled: false,
            structured_output: None,
        }
    }

    pub fn cancelled(message: impl Into<String>) -> Self {
        Self {
            code: "cancelled".to_string(),
            message: message.into(),
            cancelled: true,
            structured_output: None,
        }
    }

    pub fn into_outcome(self, tool_name: &str) -> ToolOutcome {
        let status = if self.cancelled { "aborted" } else { "error" };
        let output = self.structured_output.unwrap_or_else(|| {
            json!({
                "ok": false,
                "error": {
                    // Stage1 双写（A1）：kind 与 code 并存且值一致，message 语义不变。
                    "code": self.code.clone(),
                    "kind": self.code,
                    "message": self.message,
                }
            })
            .to_string()
        });
        ToolOutcome::from_legacy_result(ToolResult {
            tool_name: tool_name.to_string(),
            status: status.to_string(),
            output,
            duration_ms: 0,
            images: Vec::new(),
        })
    }
}

fn is_well_formed_error_code(code: &str) -> bool {
    !code.is_empty()
        && code
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn parse_structured_handler_failure(raw: &str) -> Option<DispatchError> {
    if !raw.trim_start().starts_with('{') {
        return None;
    }
    let mut value = serde_json::from_str::<Value>(raw).ok()?;
    let obj = value.as_object_mut()?;
    if obj.get("ok").and_then(Value::as_bool) != Some(false) {
        return None;
    }
    let error = obj.get_mut("error")?.as_object_mut()?;
    let code = error.get("code").and_then(Value::as_str)?.trim().to_string();
    let err_message = error
        .get("message")
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if !is_well_formed_error_code(&code) || err_message.is_empty() {
        return None;
    }
    // 保证 Stage1 双写（A1）：`error.kind` 与 `error.code` 并存。
    if error.get("kind").and_then(Value::as_str).is_none() {
        error.insert("kind".to_string(), Value::String(code.clone()));
    }
    let normalized = serde_json::to_string(&value).ok()?;
    Some(DispatchError {
        cancelled: code == "tool_cancelled",
        code,
        message: err_message,
        structured_output: Some(normalized),
    })
}

/// Build a fail-closed `DispatchError` from a handler `Err`. Composite and bridged handlers signal
/// structured errors either as a full `{ "ok": false, "error": { "code", "message", ... }, ... }`
/// JSON payload (preserving diagnostic fields like `stdout`/`stderr`/`exitCode`) or as
/// `code: message`; the code is preserved verbatim so consumers can branch on `error.code` instead
/// of everything collapsing to `handler_error` (phase-3 review P2-2). Only well-formed codes
/// (alphanumeric/dash/underscore) are lifted; everything else falls back to `handler_error`.
pub fn handler_failure(message: String) -> DispatchError {
    if let Some(structured) = parse_structured_handler_failure(&message) {
        return structured;
    }
    if let Some((code, rest)) = message.split_once(':') {
        let code = code.trim();
        let rest = rest.trim();
        let well_formed = !rest.is_empty() && is_well_formed_error_code(code);
        if well_formed {
            // wave-62 C5：桥接层把 `Run` 的取消结果转成 `tool_cancelled: …` —— 它属于**取消**
            // 语义（legacy status = `aborted`），但**错误码必须原样保留** `tool_cancelled`
            // （不得被改写成 `cancelled`，也不得新增码）。
            if code == "tool_cancelled" {
                return DispatchError {
                    code: code.to_string(),
                    message: rest.to_string(),
                    cancelled: true,
                    structured_output: None,
                };
            }
            return DispatchError::new(code.to_string(), rest.to_string());
        }
    }
    DispatchError::new("handler_error", message)
}

// ─────────────────────────────────────────────────────────────────────────────────────────────
// GovernedDispatcher
// ─────────────────────────────────────────────────────────────────────────────────────────────

/// Concrete governed dispatcher. Owns the registry truth source, an injected clock, registered
/// handlers/hooks/observers, the current turn tool view, and the in-memory control-request store.
#[derive(Debug, Clone)]
pub struct GovernedDispatcher {
    inner: Arc<Inner>,
}

/// One atomically published **tool surface generation**: the registry snapshot, the primitive
/// handler table bound to it, and the turn tool view derived from that snapshot.
///
/// ADR 0065 decision 3: a generation is immutable once published and replaced wholesale, so no
/// observer can ever see "descriptor visible but its handler is not ready" (or the reverse:
/// a handler reachable whose descriptor vanished).
#[derive(Clone)]
pub struct ToolSurfaceGeneration {
    registry: Arc<ToolRegistrySnapshot>,
    handlers: BTreeMap<String, Arc<dyn PrimitiveToolHandler>>,
    turn_view: TurnToolView,
}

impl std::fmt::Debug for ToolSurfaceGeneration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolSurfaceGeneration").finish_non_exhaustive()
    }
}

pub struct Inner {
    surface: RwLock<Arc<ToolSurfaceGeneration>>,
    clock: Arc<dyn RuntimeClock>,
    composite_handlers: Mutex<BTreeMap<String, Arc<dyn CompositeToolHandler>>>,
    composite_authority: Mutex<BTreeMap<String, BTreeSet<String>>>,
    pre_dispatch_hooks: Mutex<Vec<Arc<dyn PreDispatchHook>>>,
    policy_evaluator: RwLock<Arc<dyn ToolPolicyEvaluator>>,
    sandbox_backend: RwLock<Option<Arc<dyn SandboxBackend>>>,
    sandbox_allow_network: std::sync::atomic::AtomicBool,
    lifecycle_observers: Mutex<Vec<Arc<dyn DispatchLifecycleObserver>>>,
    pending_requests: Mutex<BTreeMap<String, PendingControlRequest>>,
    /// Durable Ask (Interaction) store (ADR 0074). `None` keeps the dispatcher memory-only
    /// (approval-only dispatchers and unit tests); the host installs the session-backed store
    /// through [`GovernedDispatcher::set_ask_store`] so pending Asks survive a restart.
    ask_store: RwLock<Option<Arc<dyn AskPersistenceStore>>>,
    default_context: RwLock<DispatchContext>,
    config: Mutex<DispatchBudgetConfig>,
    nonce_seq: AtomicU64,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inner").finish_non_exhaustive()
    }
}

impl Inner {
    /// The currently published tool surface generation (cheap `Arc` clone).
    fn surface(&self) -> Arc<ToolSurfaceGeneration> {
        Arc::clone(&self.surface.read().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    /// Copy-on-write publish of the current generation. Every mutation of the surface (handler
    /// registration, turn-view replacement, atomic swap) goes through this one door.
    fn mutate_surface(&self, mutate: impl FnOnce(&mut ToolSurfaceGeneration)) {
        let mut guard = self
            .surface
            .write().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut next = ToolSurfaceGeneration::clone(guard.as_ref());
        mutate(&mut next);
        *guard = Arc::new(next);
    }

    /// Publish a whole generation atomically.
    fn publish_surface(&self, next: ToolSurfaceGeneration) {
        *self
            .surface
            .write().unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(next);
    }
}

impl GovernedDispatcher {
    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
    pub fn new(registry: Arc<ToolRegistrySnapshot>, clock: Arc<dyn RuntimeClock>) -> Self {
        let turn_view = registry.default_turn_tool_view();
        let inner = Arc::new(Inner {
            surface: RwLock::new(Arc::new(ToolSurfaceGeneration {
                registry: Arc::clone(&registry),
                handlers: BTreeMap::new(),
                turn_view,
            })),
            clock,
            composite_handlers: Mutex::new(BTreeMap::new()),
            composite_authority: Mutex::new(BTreeMap::new()),
            pre_dispatch_hooks: Mutex::new(Vec::new()),
            policy_evaluator: RwLock::new(Arc::new(DescriptorPolicyEvaluator)),
            sandbox_backend: RwLock::new(None),
            sandbox_allow_network: std::sync::atomic::AtomicBool::new(
                crate::app_settings::resolve_sandbox_allow_network(None),
            ),
            lifecycle_observers: Mutex::new(Vec::new()),
            pending_requests: Mutex::new(BTreeMap::new()),
            ask_store: RwLock::new(None),
            default_context: RwLock::new(DispatchContext::default()),
            config: Mutex::new(DispatchBudgetConfig::default()),
            nonce_seq: AtomicU64::new(1),
        });
        Self { inner }
    }

    /// Register a primitive handler under its canonical descriptor id (`builtin:<primitive>`).
    /// Unknown descriptor ids fail closed at dispatch.
    pub fn register_handler(
        &self,
        descriptor_id: impl Into<String>,
        handler: Arc<dyn PrimitiveToolHandler>,
    ) {
        let descriptor_id = descriptor_id.into();
        self.inner
            .mutate_surface(|surface| {
                surface.handlers.insert(descriptor_id, handler);
            });
    }

    /// ADR 0065 decision 3 — the atomic tool-surface swap seam (T2's prerequisite).
    ///
    /// Publishes **snapshot + primitive handler table + derived turn view as one unit**: either
    /// the whole generation becomes visible or none of it does, so an observer can never see a
    /// descriptor whose handler is not yet registered (that intermediate state is exactly what a
    /// two-step "set registry, then register handlers" API would expose to a concurrent dispatch).
    ///
    /// Contract (ADR 0065 decision 3, frozen as the outward-facing seam T2 builds on):
    /// - **整面替换 (wholesale replacement)**: `handlers` replaces the primitive handler table —
    ///   it is not a merge. The published generation swaps registry snapshot + handler table +
    ///   derived turn view together, so no entry of the previous surface (descriptor *or*
    ///   execution body) survives the swap.
    /// - `snapshot_id` must match `registry.snapshot_id` (both are the same fact; the argument is
    ///   the caller's assertion, re-checked against the snapshot it hands over).
    /// - **整面自洽校验 (whole-surface self-consistency)**: the pair is validated before anything
    ///   is published. Rejected with `Err` + the previous surface left fully intact when:
    ///   (a) a descriptor introduced by this swap has no handler — that would create exactly the
    ///   visible-but-unexecutable entry the atomic unit must make unobservable; (b) a descriptor
    ///   that already had a handler loses it — a swap may not silently amputate an execution body;
    ///   (c) a handler names a descriptor the new snapshot does not own — a stale/ghost binding;
    ///   (d) duplicate handlers for one descriptor. Descriptors that were already published
    ///   without a handler (builtin handlers registered separately after construction) are not
    ///   retroactively required to have one; dispatch keeps failing closed with
    ///   `no_handler_registered` for them.
    /// - Composite handlers/authority are not part of the swap (they are builtin-only, registered
    ///   at assembly time); external descriptors must not declare composites.
    pub fn swap_tool_surface(
        &self,
        snapshot_id: &str,
        registry: ToolRegistrySnapshot,
        handlers: Vec<(String, Arc<dyn PrimitiveToolHandler>)>,
    ) -> Result<(), String> {
        let snapshot_id = snapshot_id.trim();
        if snapshot_id.is_empty() {
            return Err("tool surface snapshot id cannot be empty".to_string());
        }
        if snapshot_id != registry.snapshot_id {
            return Err(format!(
                "tool surface snapshot id `{snapshot_id}` does not match registry snapshot `{}`",
                registry.snapshot_id
            ));
        }

        let mut handler_table: BTreeMap<String, Arc<dyn PrimitiveToolHandler>> = BTreeMap::new();
        for (descriptor_id, handler) in handlers {
            let descriptor_id = descriptor_id.trim().to_string();
            if descriptor_id.is_empty() {
                return Err("tool surface handler descriptor id cannot be empty".to_string());
            }
            if handler_table.insert(descriptor_id.clone(), handler).is_some() {
                return Err(format!(
                    "tool surface contains a duplicate handler for descriptor `{descriptor_id}`"
                ));
            }
        }

        // Atomicity precondition (ADR 0065 decision 3): the generation is only published when
        // descriptors and handlers agree for every entry this swap actually *introduces* —
        //   (a) a descriptor that is new relative to the current surface must arrive with its
        //       handler (otherwise the swap itself would create a visible-but-unexecutable
        //       entry: the exact torn state the atomic unit must make unobservable), and
        //   (b) a descriptor that already had a handler must keep one (a swap may not silently
        //       amputate the execution body of a retained, already-executable descriptor).
        //
        // Descriptors that were already published *without* a handler (e.g. a dispatcher whose
        // builtin handlers are registered separately after construction) are not retroactively
        // required to have one: that configuration predates the swap, and dispatch keeps failing
        // closed with `no_handler_registered`.
        //
        // A handler whose descriptor the snapshot does not own is a stale binding and is rejected
        // too. Nothing is published on rejection, so the previous surface stays fully intact.
        let current = self.inner.surface();
        let missing_handlers = registry
            .descriptors
            .iter()
            .map(|descriptor| descriptor.identity.descriptor_id.as_str())
            .filter(|descriptor_id| {
                if handler_table.contains_key(*descriptor_id) {
                    return false;
                }
                let previously_known = current
                    .registry
                    .descriptors
                    .iter()
                    .any(|descriptor| descriptor.identity.descriptor_id == *descriptor_id);
                !previously_known || current.handlers.contains_key(*descriptor_id)
            })
            .collect::<Vec<_>>();
        if !missing_handlers.is_empty() {
            return Err(format!(
                "tool surface swap rejected: descriptors without a handler: {}",
                missing_handlers.join(", ")
            ));
        }
        let unknown_handlers = handler_table
            .keys()
            .filter(|descriptor_id| {
                registry
                    .descriptors
                    .iter()
                    .all(|descriptor| &descriptor.identity.descriptor_id != *descriptor_id)
            })
            .cloned()
            .collect::<Vec<_>>();
        if !unknown_handlers.is_empty() {
            return Err(format!(
                "tool surface swap rejected: handlers without a descriptor in snapshot `{snapshot_id}`: {}",
                unknown_handlers.join(", ")
            ));
        }

        let registry = Arc::new(registry);
        let turn_view = registry.default_turn_tool_view();
        self.inner.publish_surface(ToolSurfaceGeneration {
            registry,
            handlers: handler_table,
            turn_view,
        });
        Ok(())
    }

    /// ADR 0065 decision 6: adopt an external `ToolProvider` as a governed tool source.
    ///
    /// The provider's descriptors join the registry snapshot atomically together with their
    /// `ExternalToolHandler` bindings (one `ToolSurfaceGeneration` publish), so the external
    /// descriptors become model-visible only at the same instant they become executable. Every
    /// external invocation then walks the full governed pipeline — origin authorization, schema
    /// validation, policy decision, budget reservation, exactly-once lifecycle record — because
    /// it is dispatched by `descriptor_id` through the same handler table as builtin tools.
    ///
    /// Re-registering the same `source_id` replaces that source **wholesale**: its previous
    /// descriptors and their handler bindings are pruned in the same atomic publish, so a reload
    /// can never leave a stale `Arc<dyn ToolProvider>` (and, for MCP, a live child process) bound
    /// to a descriptor the new snapshot no longer owns. The pruned bindings are dropped as part of
    /// the publish; `McpToolProvider`/`McpClient` release their child process in `Drop`.
    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
    pub fn register_tool_provider(
        &self,
        provider: Arc<dyn crate::tools::ToolProvider>,
    ) -> Result<(), String> {
        use crate::tool_runtime::ExternalToolHandler;
        use crate::tools::ToolDescriptorSource;

        let source_id = provider.source_id().trim().to_string();
        if source_id.is_empty() {
            return Err("tool provider source id cannot be empty".to_string());
        }
        if source_id == "builtin-tools" {
            return Err("tool provider cannot claim the builtin-tools source".to_string());
        }

        let descriptors = provider.list_tools();
        for descriptor in &descriptors {
            let descriptor_id = &descriptor.identity.descriptor_id;
            if descriptor.identity.source == ToolDescriptorSource::Builtin {
                return Err(format!(
                    "tool provider `{source_id}` cannot register builtin descriptor `{descriptor_id}`"
                ));
            }
            if descriptor.handler_provenance.source_id != source_id {
                return Err(format!(
                    "tool provider `{source_id}` returned descriptor `{descriptor_id}` owned by source `{}`",
                    descriptor.handler_provenance.source_id
                ));
            }
        }

        let current = self.inner.surface();
        let base_snapshot_id = current
            .registry
            .snapshot_id
            .split("::")
            .next()
            .unwrap_or(current.registry.snapshot_id.as_str())
            .to_string();
        let next_snapshot_id = format!("{base_snapshot_id}::{source_id}");
        // Registry-side validation (identity, namespace, provenance, reserved aliases, duplicate
        // ids/aliases) happens here — an invalid external descriptor never becomes visible.
        let next_registry = current
            .registry
            .replace_source(&source_id, next_snapshot_id, descriptors.clone())?;

        // L3-B3：同一 `source_id` 重注册 = **该来源整代替换**，不是叠加。
        // 先剪除该来源的旧 descriptor binding（handler 表），再装入新 binding；被剪除的
        // `Arc<dyn PrimitiveToolHandler>` 在此处释放 ⇒ `Arc<dyn ToolProvider>` 引用计数归零 ⇒
        // provider/子进程随之 Drop（MCP 重载不再永久持有上一代 server 子进程）。
        let replaced_source_ids = current
            .registry
            .descriptors
            .iter()
            .filter(|descriptor| {
                descriptor.handler_provenance.source_id == source_id
                    && descriptor.identity.source != ToolDescriptorSource::Builtin
            })
            .map(|descriptor| descriptor.identity.descriptor_id.clone())
            .collect::<Vec<_>>();

        let mut handlers = current.handlers.clone();
        for descriptor_id in &replaced_source_ids {
            handlers.remove(descriptor_id);
        }
        for descriptor in &descriptors {
            handlers.insert(
                descriptor.identity.descriptor_id.clone(),
                Arc::new(ExternalToolHandler::new(Arc::clone(&provider))),
            );
        }

        let next_registry = Arc::new(next_registry);
        let turn_view = next_registry.default_turn_tool_view();
        self.inner.publish_surface(ToolSurfaceGeneration {
            registry: next_registry,
            handlers,
            turn_view,
        });
        Ok(())
    }

    /// Register a composite handler. Children are limited to the descriptor's declared
    /// `composed_descriptor_ids` (or any authority granted via
    /// `register_composite_handler_with_authority`).
    pub fn register_composite_handler(
        &self,
        descriptor_id: impl Into<String>,
        handler: Arc<dyn CompositeToolHandler>,
    ) {
        self.inner
            .composite_handlers
            .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(descriptor_id.into(), handler);
    }

    /// Register a composite handler together with an explicit allowed-child authority set. The
    /// runtime authority is unioned with the descriptor's declared `composed_descriptor_ids`.
    /// This is the only way to author dynamic composites whose children are not statically
    /// declared in the registry.
    pub fn register_composite_handler_with_authority(
        &self,
        descriptor_id: impl Into<String>,
        allowed_child_ids: Vec<String>,
        handler: Arc<dyn CompositeToolHandler>,
    ) {
        let descriptor_id = descriptor_id.into();
        self.inner
            .composite_handlers
            .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(descriptor_id.clone(), handler);
        let authority = allowed_child_ids.into_iter().collect::<BTreeSet<_>>();
        self.inner
            .composite_authority
            .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(descriptor_id, authority);
    }

    /// Register a mutable pre-dispatch hook. Hooks run in registration order for every
    /// invocation and may only rewrite arguments.
    pub fn register_pre_dispatch_hook(&self, hook: Arc<dyn PreDispatchHook>) {
        self.inner
            .pre_dispatch_hooks
            .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(hook);
    }

    /// Replace the policy evaluator (defaults to `DescriptorPolicyEvaluator`).
    pub fn register_policy_evaluator(&self, evaluator: Arc<dyn ToolPolicyEvaluator>) {
        *self
            .inner
            .policy_evaluator
            .write().unwrap_or_else(std::sync::PoisonError::into_inner) = evaluator;
    }

    /// Register a sandbox backend. Execute-scope descriptors are validated against it when
    /// present; when absent no sandbox check runs (the runtime decides its own enforcement).
    pub fn register_sandbox_backend(&self, backend: Arc<dyn SandboxBackend>) {
        *self
            .inner
            .sandbox_backend
            .write().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(backend);
    }

    /// 配置预检阶段 `SandboxRequest.allow_network` 的生效值（与 `ToolRouter` 保持同源）。
    #[expect(clippy::fn_params_excessive_bools, reason = "explicit allow_network sandbox flag")]
    pub fn set_sandbox_allow_network(&self, allow_network: bool) {
        self.inner
            .sandbox_allow_network
            .store(allow_network, Ordering::Relaxed);
    }

    /// 返回当前已注册沙箱后端与网络开关的权威执行边界摘要（单一真相源，零子进程开销）。
    pub fn execution_boundary_summary(&self) -> String {
        let allow_network = self.inner.sandbox_allow_network.load(Ordering::Relaxed);
        let guard = self
            .inner
            .sandbox_backend
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.as_deref() {
            Some(backend) => crate::sandbox::execution_boundary_summary(backend, allow_network),
            None => crate::sandbox::execution_boundary_summary(
                &crate::sandbox::NoSandboxBackend,
                allow_network,
            ),
        }
    }

    /// Register an exactly-once lifecycle observer.
    pub fn register_lifecycle_observer(&self, observer: Arc<dyn DispatchLifecycleObserver>) {
        self.inner
            .lifecycle_observers
            .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(observer);
    }

    /// Replace the current turn tool view. Model origins may only reach descriptors visible in
    /// this view; a snapshot mismatch with the registry fails closed at dispatch.
    ///
    /// The view is part of the published tool-surface generation, so replacing it is a
    /// copy-on-write publish of that generation (never a torn update).
    pub fn set_turn_view(&self, view: TurnToolView) {
        self.inner.mutate_surface(|surface| surface.turn_view = view);
    }

    pub fn turn_view(&self) -> TurnToolView {
        self.inner.surface().turn_view.clone()
    }

    pub fn set_default_context(&self, context: DispatchContext) {
        *self
            .inner
            .default_context
            .write().unwrap_or_else(std::sync::PoisonError::into_inner) = context;
    }

    pub fn default_context(&self) -> DispatchContext {
        self.inner
            .default_context
            .read().unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn set_budget_config(&self, config: DispatchBudgetConfig) {
        *self
            .inner
            .config
            .lock().unwrap_or_else(std::sync::PoisonError::into_inner) = config;
    }

    /// Full governed dispatch with explicit context facts.
    #[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
    #[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
    pub fn dispatch_governed(&self, request: ToolDispatchRequest, context: &DispatchContext) -> ToolOutcome {
        let started = Instant::now();
        let pipeline = self.inner.top_level_dispatch(&request, context);
        let record = build_lifecycle_record(
            request.descriptor_id.clone(),
            request.call_id.clone(),
            None,
            request.origin,
            0,
            &pipeline.outcome,
            pipeline.decision.as_ref(),
            pipeline.final_args_digest.clone(),
            started.elapsed().as_millis() as u64,
        );
        self.inner.emit(&record);
        pipeline.outcome
    }

    /// Current registry truth source (the snapshot of the published tool-surface generation).
    ///
    /// Returns the `Arc` rather than a borrow because the surface can be swapped atomically
    /// (`swap_tool_surface` / `register_tool_provider`): a borrowed reference would have to be
    /// held across a publish, which the generation model deliberately forbids.
    pub fn registry(&self) -> Arc<ToolRegistrySnapshot> {
        Arc::clone(&self.inner.surface().registry)
    }

    /// Injected clock (expiry / decision timestamps).
    pub fn clock(&self) -> &dyn RuntimeClock {
        self.inner.clock.as_ref()
    }

    // ── control request store ──────────────────────────────────────────────────────────────

    /// Snapshot of every pending control request.
    pub fn pending_requests(&self) -> Vec<PendingControlRequest> {
        self.inner
            .pending_requests
            .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    pub fn pending_request(&self, request_id: &str) -> Option<PendingControlRequest> {
        self.inner
            .pending_requests
            .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(request_id)
            .cloned()
    }

    /// Consume a `PendingControlRequest` as a host approval. CAS semantics reject replay,
    /// expiry, cross-session, version/nonce, descriptor, and source-version mismatches.
    pub fn approve_control_request(
        &self,
        request_id: &str,
        authorization: &ControlRequestAuthorization,
    ) -> Result<ControlRequestConsumed, String> {
        self.inner.consume_control_request(
            request_id,
            authorization,
            Some(PendingControlRequestKind::Approval),
            PendingControlRequestState::Consumed,
        )
    }

    /// Consume a `PendingControlRequest` as an interaction answer (the `Ask` control path).
    pub fn answer_control_request(
        &self,
        request_id: &str,
        authorization: &ControlRequestAuthorization,
    ) -> Result<ControlRequestConsumed, String> {
        self.inner.consume_control_request(
            request_id,
            authorization,
            Some(PendingControlRequestKind::Interaction),
            PendingControlRequestState::Consumed,
        )
    }

    /// Consume a `PendingControlRequest` as a cancellation (any request kind).
    pub fn cancel_control_request(
        &self,
        request_id: &str,
        authorization: &ControlRequestAuthorization,
    ) -> Result<ControlRequestConsumed, String> {
        self.inner.consume_control_request(
            request_id,
            authorization,
            None,
            PendingControlRequestState::Cancelled,
        )
    }

    /// Retired: wall-clock expiry never reclaims a pending control request (ADR 0074, now applied
    /// to **both** Ask and Approval).
    ///
    /// An unanswered Ask *or* approval is session state: it is reclaimed only by an explicit
    /// decision (answer / approve / deny), a supersede (a newer user message) or session archive
    /// (GC) — never by the clock. `expires_at_ms` is inert trace metadata only. This method is kept
    /// as a **no-op** (always returns 0) so host APIs (`ask_expire`), the TUI reconciliation sweep
    /// and existing callers keep compiling without a semantic cliff; nothing is transitioned to
    /// `Expired` here.
    pub fn expire_control_requests(&self, _now_ms: u64) -> usize {
        0
    }

    // ── durable Ask store (ADR 0074) ───────────────────────────────────────────────────────

    /// Install the durable Ask store shared with the host control plane. From this point on every
    /// `Interaction` (Ask) control request is persisted on creation, and the host can list/recover
    /// it after a process restart. Approvals are untouched by this seam.
    pub fn set_ask_store(&self, store: Arc<dyn AskPersistenceStore>) {
        *self
            .inner
            .ask_store
            .write().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(store);
    }

    /// The installed durable Ask store, when the host wired one.
    pub fn ask_store(&self) -> Option<Arc<dyn AskPersistenceStore>> {
        self.inner
            .ask_store
            .read().unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Mirror a persisted Ask record into the in-memory control-request store, so a record created
    /// by another instance (or before a restart) can flow through the same consume/resume paths.
    ///
    /// The descriptor/digest facts are not part of the durable record: the store is the CAS
    /// authority for a persisted Ask, and the mirror only exists so `graph_resume_ask` and the
    /// answer-landing paths can see a `Consumed`/`Cancelled` state. `state` therefore is the
    /// post-transition state the caller already committed to disk.
    pub fn hydrate_persisted_ask(
        &self,
        record: &PersistedAsk,
        state: PendingControlRequestState,
    ) -> PendingControlRequest {
        let hydration_marker = format!("persisted:{}", record.request_id);
        let hydrated = PendingControlRequest {
            request_id: record.request_id.clone(),
            request_kind: record.kind.clone(),
            session_id: Some(record.session_id.clone()),
            run_id: record.run_id.clone(),
            turn_id: record.turn_id.clone(),
            call_id: record.call_id.clone(),
            descriptor_snapshot_id: hydration_marker.clone(),
            descriptor_id: hydration_marker.clone(),
            final_args_digest: hydration_marker.clone(),
            policy_digest: hydration_marker,
            nonce: record.nonce.clone(),
            version: record.version,
            // No TTL for Ask: the deadline is never a product verdict (ADR 0074).
            expires_at_ms: u64::MAX,
            state,
            prompt: Some(record.prompt.clone()),
            options: Some(json!(record.options)),
            multi_select: record.multi_select.then_some(true),
            intent: record.intent.clone(),
        };
        self.inner
            .pending_requests
            .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(record.request_id.clone(), hydrated.clone());
        hydrated
    }

    /// Collapse every still-pending Ask of a session into `Cancelled`.
    ///
    /// The in-memory mirror only carries the dispatcher's coarse state set, so a lifecycle
    /// disposition decided elsewhere (e.g. `Superseded` for a new user message, `Orphaned` for an
    /// archived session) is mirrored as the terminal `Cancelled` state — the persisted record keeps
    /// the precise disposition. Returns how many mirrors were closed.
    pub fn close_pending_asks_of_session(&self, session_id: &str) -> usize {
        let mut store = self
            .inner
            .pending_requests
            .lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut closed = 0;
        for request in store.values_mut() {
            if request.request_kind != PendingControlRequestKind::Interaction {
                continue;
            }
            if request.session_id.as_deref() != Some(session_id) {
                continue;
            }
            if request.state != PendingControlRequestState::Pending {
                continue;
            }
            request.state = PendingControlRequestState::Cancelled;
            request.version = request.version.saturating_add(1);
            closed += 1;
        }
        closed
    }
}

impl ToolDispatcher for GovernedDispatcher {
    fn dispatch(&self, request: ToolDispatchRequest) -> ToolOutcome {
        let context = self.default_context();
        self.dispatch_governed(request, &context)
    }
}

// ─────────────────────────────────────────────────────────────────────────────────────────────
// Pipeline implementation
// ─────────────────────────────────────────────────────────────────────────────────────────────

struct PipelineOutcome {
    outcome: ToolOutcome,
    decision: Option<PermissionDecision>,
    final_args_digest: String,
}

impl Inner {
    #[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
    fn top_level_dispatch(
        self: &Arc<Self>,
        request: &ToolDispatchRequest,
        context: &DispatchContext,
    ) -> PipelineOutcome {
        // L3-B1（ADR 0065 decision 3 / 单一真值）：**每次 top-level dispatch 在入口捕获一次
        // surface generation**，并把它贯穿 preflight / handler / 生命周期记录 / 子派发。
        // 任何中途重读 live slot 都会让一次 publish（`swap_tool_surface` / `register_tool_provider`）
        // 把一次调用撕成两代：「按 G1 授权、跑 G2 执行体」。
        let surface = self.surface();
        let Some(descriptor) = Self::resolve_descriptor_in(&surface, &request.descriptor_id) else {
            return PipelineOutcome {
                outcome: DispatchError::new(
                    "unknown_descriptor",
                    format!("unknown tool descriptor `{}`", request.descriptor_id),
                )
                .into_outcome(&request.descriptor_id),
                decision: None,
                final_args_digest: String::new(),
            };
        };

        // Step 1: origin authorization + exposure.
        if let Err(error) = self.authorize_origin(&request.origin, &descriptor, &surface) {
            return PipelineOutcome {
                outcome: error.into_outcome(&request.descriptor_id),
                decision: None,
                final_args_digest: String::new(),
            };
        }

        // Step 5: per-invocation budget ledger and cancellation token. Legacy-compatibility mode
        // disables the descriptor's output-byte/deadline caps entirely (0 = unlimited in the
        // ledger), reproducing the legacy `ToolRouter`'s behavior at the runtime switch.
        let config = self.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let (max_bytes, max_duration_ms) = if config.unbounded_output_and_deadline {
            (0u64, 0u64)
        } else {
            (
                if config.max_result_bytes > 0 {
                    config.max_result_bytes
                } else {
                    descriptor.execution_policy.result_budget_bytes as u64
                },
                descriptor.execution_policy.default_timeout_ms,
            )
        };
        let ledger = Arc::new(BudgetLedger::new(
            config.max_composite_calls,
            config.max_concurrency,
            max_bytes,
            self.clock.now_ms(),
            max_duration_ms,
        ));
        // wave-62 A2（融合而非复用）：本调用**自有**取消令牌（composite 的 `children.cancel()`
        // 只 cancel 它，绝不 cancel turn 令牌毒化整轮）；turn 令牌另经 `context.turn_cancellation`
        // 在闸门/收口处**并集**判定。`turn_cancellation: None` 时行为与 wave-61 完全一致。
        let cancellation = Arc::new(CancellationToken::new());
        let turn_cancellation = context.turn_cancellation.clone();
        let turn_cancelled = || {
            turn_cancellation
                .as_ref()
                .is_some_and(|token| token.is_cancelled())
        };

        // Steps 2-4: raw validation, hooks, final validation, permission/sandbox decision.
        let ready = match self.preflight_descriptor(&request.origin, context, request, &descriptor) {
            Ok(ready) => ready,
            Err(error) => {
                return PipelineOutcome {
                    outcome: error.into_outcome(&request.descriptor_id),
                    decision: None,
                    final_args_digest: String::new(),
                }
            }
        };

        let outcome = match ready.decision.verdict {
            PermissionVerdict::Deny => deny_outcome(&request.descriptor_id, &ready),
            PermissionVerdict::ApprovalRequired | PermissionVerdict::WaitingHost => {
                match self.persist_pending_request(context, request, &ready, &surface, &cancellation, &turn_cancelled) {
                    Ok(outcome) => outcome,
                    Err(error) => error.into_outcome(&request.descriptor_id),
                }
            }
            PermissionVerdict::Allow => {
                // Steps 5-6: gates, then handler execution.
                // wave-62 A2：闸门与收口都判「自有令牌 OR turn 令牌」。
                let gate = if turn_cancelled() {
                    Err(DispatchError::cancelled("tool invocation cancelled"))
                } else {
                    check_budget_gates(&cancellation, &ledger, self.clock.as_ref())
                };
                if let Err(error) = gate {
                    error.into_outcome(&request.descriptor_id)
                } else {
                    let started = Instant::now();
                    self.execute_allow_branch(
                        &descriptor,
                        request,
                        &ready,
                        &ledger,
                        &cancellation,
                        context,
                        &surface,
                        started,
                        if turn_cancelled() {
                            TurnCancelState::Cancelled
                        } else {
                            TurnCancelState::Active
                        },
                    )
                }
            }
        };

        PipelineOutcome {
            outcome,
            decision: Some(ready.decision.clone()),
            final_args_digest: ready.final_args_digest,
        }
    }

    #[expect(clippy::unused_self, reason = "保持方法接收者签名以维持模块接口一致性")]
    fn authorize_origin(
        &self,
        origin: &InvocationOrigin,
        descriptor: &ToolDescriptor,
        surface: &ToolSurfaceGeneration,
    ) -> Result<(), DispatchError> {
        match origin {
            InvocationOrigin::Model => {
                if descriptor.exposure == ToolExposure::Internal {
                    return Err(DispatchError::new(
                        "origin_not_authorized",
                        format!(
                            "model origin cannot call internal descriptor `{}`",
                            descriptor.identity.descriptor_id
                        ),
                    ));
                }
                // Turn view and registry ship in the same generation, so this check is a
                // consistency invariant of the published surface (it can only trip if a caller
                // installed a hand-built view from another snapshot generation).
                let view = &surface.turn_view;
                if view.snapshot_id != surface.registry.snapshot_id {
                    return Err(DispatchError::new(
                        "turn_view_snapshot_mismatch",
                        format!(
                            "turn view snapshot `{}` does not match registry snapshot `{}`",
                            view.snapshot_id, surface.registry.snapshot_id
                        ),
                    ));
                }
                if !view.allows_model_descriptor(&descriptor.identity.descriptor_id) {
                    return Err(DispatchError::new(
                        "origin_not_authorized",
                        format!(
                            "descriptor `{}` is not visible in the current turn tool view",
                            descriptor.identity.descriptor_id
                        ),
                    ));
                }
                Ok(())
            }
            InvocationOrigin::Host | InvocationOrigin::System => {
                // Trusted adapter origins may reach any descriptor, including internal
                // descriptors and deferred (non-elevated) descriptors. Bare model and
                // lineage-less child origins cannot.
                Ok(())
            }
            InvocationOrigin::Child => Err(DispatchError::new(
                "origin_not_authorized",
                "child origin requires a bounded child dispatch context",
            )),
        }
    }

    /// Steps 2-4 of the pipeline: raw validation, mutable hooks, final validation, and the
    /// permission/sandbox decision over the final normalized arguments.
    fn preflight_descriptor(
        &self,
        origin: &InvocationOrigin,
        context: &DispatchContext,
        request: &ToolDispatchRequest,
        descriptor: &ToolDescriptor,
    ) -> Result<PreflightedChild, DispatchError> {
        validate_against_schema(&request.arguments, &descriptor.input_schema, "$", 0).map_err(
            |message| {
                DispatchError::new(
                    "invalid_arguments",
                    format!(
                        "arguments for `{}` are invalid: {message}",
                        descriptor.identity.descriptor_id
                    ),
                )
            },
        )?;

        let mut final_arguments = request.arguments.clone();
        let hooks = self
            .pre_dispatch_hooks
            .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for hook in hooks {
            final_arguments = hook
                .rewrite(
                    &descriptor.identity.descriptor_id,
                    origin,
                    &request.call_id,
                    final_arguments,
                )
                .map_err(|message| {
                    DispatchError::new(
                        "pre_dispatch_hook_error",
                        format!(
                            "pre-dispatch hook rejected `{}`: {message}",
                            descriptor.identity.descriptor_id
                        ),
                    )
                })?;
        }

        validate_against_schema(&final_arguments, &descriptor.input_schema, "$", 0).map_err(
            |message| {
                DispatchError::new(
                    "invalid_arguments",
                    format!(
                        "hooked arguments for `{}` are invalid: {message}",
                        descriptor.identity.descriptor_id
                    ),
                )
            },
        )?;

        let evaluator = self
            .policy_evaluator
            .read().unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let decision =
            evaluator.evaluate_with_context(descriptor, origin, &final_arguments, context);

        // The sandbox gate applies only to executions the policy allows, so a denied or
        // approval-required invocation surfaces its real verdict instead of being masked by
        // sandbox availability. Absence of a registered backend fails closed (design.md
        // Decision 7: no sandbox backend => autonomous Execute is not allowed).
        if decision.verdict == PermissionVerdict::Allow && self.requires_sandbox(descriptor) {
            let backend = self
                .sandbox_backend
                .read().unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let backend = backend.as_deref().ok_or_else(|| {
                DispatchError::new(
                    "sandbox_unavailable",
                    format!(
                        "descriptor `{}` requires a sandbox but no sandbox backend is registered",
                        descriptor.identity.descriptor_id
                    ),
                )
            })?;
            if backend.availability() == SandboxAvailability::Unavailable {
                return Err(DispatchError::new(
                    "sandbox_unavailable",
                    format!(
                        "descriptor `{}` requires a sandbox that is unavailable",
                        descriptor.identity.descriptor_id
                    ),
                ));
            }
            let sandbox_request = SandboxRequest {
                workspace_root: context
                    .workspace_root
                    .clone()
                    .unwrap_or_else(|| ".".to_string()),
                allow_network: self.sandbox_allow_network.load(Ordering::Relaxed),
                environment_allowlist: Vec::new(),
                isolate_environment: true,
            };
            if let Err(message) = backend.validate(&sandbox_request) {
                return Err(DispatchError::new(
                    "sandbox_denied",
                    format!(
                        "sandbox rejected `{}`: {message}",
                        descriptor.identity.descriptor_id
                    ),
                ));
            }
        }

        let final_args_digest = stable_digest(&final_arguments);
        let policy_digest = stable_digest(&policy_payload(descriptor, &decision));
        Ok(PreflightedChild {
            descriptor: descriptor.clone(),
            final_arguments,
            decision,
            final_args_digest,
            policy_digest,
        })
    }

    #[expect(clippy::unused_self, reason = "保持方法接收者签名以维持模块接口一致性")]
    fn requires_sandbox(&self, descriptor: &ToolDescriptor) -> bool {
        descriptor.kind == ToolKind::Execute
            || descriptor
                .permission_declaration
                .scopes
                .contains(&ToolPermissionScope::WorkspaceExecute)
    }

    /// Step 6: run the registered primitive handler or the composite handler with a restricted
    /// `ChildDispatch`.
    #[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
    fn run_handler(
        self: &Arc<Self>,
        request: &ToolDispatchRequest,
        ready: &PreflightedChild,
        ledger: &Arc<BudgetLedger>,
        cancellation: &Arc<CancellationToken>,
        context: &DispatchContext,
        surface: &Arc<ToolSurfaceGeneration>,
    ) -> Result<Value, DispatchError> {
        let descriptor = &ready.descriptor;
        // 执行体必须来自**同一次捕获的代**，不得再读 live slot（L3-B1）。
        if let Some(handler) = surface
            .handlers
            .get(&descriptor.identity.descriptor_id)
            .cloned()
        {
            return handler
                .execute(&PrimitiveToolHandlerRequest::from_dispatch_context(
                    descriptor.identity.descriptor_id.clone(),
                    ready.final_arguments.clone(),
                    context,
                ))
                .map_err(handler_failure);
        }
        if let Some(composite_handler) = self.get_composite_handler(&descriptor.identity.descriptor_id)
        {
            let child_context = self.composite_child_context(
                request,
                descriptor,
                vec![descriptor.identity.descriptor_id.clone()],
                0,
                context,
                ledger,
                cancellation,
            );
            // The child runner is pinned to the surface generation this composite started in: its
            // `registry()` (read by composites for conservative permission aggregation) must agree
            // with the handlers the children are dispatched to.
            let child_dispatch = ChildDispatch::new(
                Arc::new(PinnedSurfaceRunner {
                    inner: Arc::clone(self),
                    surface: Arc::clone(surface),
                }) as Arc<dyn ChildDispatchRunner>,
                child_context,
            );
            let composite_request = CompositeToolHandlerRequest {
                descriptor_id: descriptor.identity.descriptor_id.clone(),
                call_id: request.call_id.clone(),
                arguments: ready.final_arguments.clone(),
            };
            return composite_handler
                .execute(&composite_request, &child_dispatch)
                .map_err(handler_failure);
        }
        Err(DispatchError::new(
            "no_handler_registered",
            format!(
                "no primitive handler or composite handler registered for `{}`",
                descriptor.identity.descriptor_id
            ),
        ))
    }

    #[expect(clippy::too_many_arguments, reason = "explicit parameter list preserves stable internal/public call-site contract")]
    fn composite_child_context(
        &self,
        request: &ToolDispatchRequest,
        descriptor: &ToolDescriptor,
        lineage: Vec<String>,
        depth: u32,
        context: &DispatchContext,
        ledger: &Arc<BudgetLedger>,
        cancellation: &Arc<CancellationToken>,
    ) -> ChildDispatchContext {
        ChildDispatchContext {
            parent_call_id: request.call_id.clone(),
            parent_descriptor_id: descriptor.identity.descriptor_id.clone(),
            lineage,
            depth,
            allowed_child_ids: self.allowed_children_for(descriptor),
            ledger: Arc::clone(ledger),
            cancellation: Arc::clone(cancellation),
            context: context.clone(),
            clock: Arc::clone(&self.clock),
            suspended: Arc::new(AtomicBool::new(false)),
        }
    }

    #[expect(clippy::unused_self, reason = "保持方法接收者签名以维持模块接口一致性")]
    #[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
    #[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
    #[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
    fn finalize_execution(
        &self,
        descriptor: &ToolDescriptor,
        request: &ToolDispatchRequest,
        handler_result: Result<Value, DispatchError>,
        ledger: &BudgetLedger,
        started: Instant,
        turn_cancelled: bool,
    ) -> ToolOutcome {
        // wave-62 C2/C5：**取消优先**。优先级：
        // ① handler 自己报告了取消（如 `Run` 的 `tool_cancelled`）⇒ **保真其错误码**，
        //    不覆盖成通用 `cancelled`（契约补遗 v2：码必须原样保留）；
        // ② 本轮 turn 令牌已取消 ⇒ fail-closed 为 `Cancelled`；
        // ③ 其余按原语义。
        match handler_result {
            Err(error) if error.cancelled => error.into_outcome(&request.descriptor_id),
            _ if turn_cancelled => {
                DispatchError::cancelled("tool invocation cancelled")
                    .into_outcome(&request.descriptor_id)
            }
            Ok(value) => {
                let (sanitized_value, images) = extract_view_image_payload(
                    &descriptor.identity.model_name,
                    &request.descriptor_id,
                    &value,
                );
                let output = render_output(&sanitized_value);
                if let Err(message) = ledger.reserve_bytes(output.len() as u64) {
                    return DispatchError::new("output_budget_exceeded", message)
                        .into_outcome(&request.descriptor_id);
                }
                ToolOutcome::from_legacy_result(ToolResult {
                    tool_name: descriptor.identity.model_name.clone(),
                    status: "ok".to_string(),
                    output,
                    duration_ms: started.elapsed().as_millis() as u64,
                    images,
                })
            }
            Err(mut error) => {
                if let Some(ref structured) = error.structured_output {
                    let bytes = u64::try_from(structured.len()).unwrap_or(u64::MAX);
                    if ledger.reserve_bytes(bytes).is_err() {
                        error.structured_output = None;
                    }
                }
                error.into_outcome(&request.descriptor_id)
            }
        }
    }

    /// Resolve a raw invocation name **inside a pinned generation**. The registry snapshot matches
    /// aliases (product names, primitives, namespaced aliases); the dispatcher additionally matches
    /// the canonical `descriptor_id` itself so callers can invoke a tool by its stable identity.
    ///
    /// Returns an owned descriptor so the caller cannot accidentally keep borrowing the slot.
    fn resolve_descriptor_in(
        surface: &ToolSurfaceGeneration,
        raw_name: &str,
    ) -> Option<ToolDescriptor> {
        if let Some(descriptor) = surface.registry.resolve(raw_name) {
            return Some(descriptor.clone());
        }
        let trimmed = raw_name.trim();
        surface
            .registry
            .descriptors
            .iter()
            .find(|descriptor| descriptor.identity.descriptor_id == trimmed)
            .cloned()
    }


    fn get_composite_handler(&self, descriptor_id: &str) -> Option<Arc<dyn CompositeToolHandler>> {
        self.composite_handlers
            .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(descriptor_id)
            .cloned()
    }

    fn allowed_children_for(&self, descriptor: &ToolDescriptor) -> BTreeSet<String> {
        let mut allowed: BTreeSet<String> = descriptor
            .composed_descriptor_ids
            .iter()
            .cloned()
            .collect();
        if let Some(authority) = self
            .composite_authority
            .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&descriptor.identity.descriptor_id)
        {
            allowed.extend(authority.iter().cloned());
        }
        allowed
    }

    /// Step 7: persist a `PendingControlRequest` and return a pending control outcome. Without
    /// an interactive host the invocation fails closed with `interaction_unavailable`.
    fn persist_pending_request(
        &self,
        context: &DispatchContext,
        request: &ToolDispatchRequest,
        ready: &PreflightedChild,
        surface: &ToolSurfaceGeneration,
        cancellation: &CancellationToken,
        turn_cancelled: &impl Fn() -> bool,
    ) -> Result<ToolOutcome, DispatchError> {
        // Cancelled before persisting: fail closed and never solidify a pending control request.
        if cancellation.is_cancelled() || turn_cancelled() {
            return Err(DispatchError::cancelled("tool invocation cancelled"));
        }
        if !context.host_control_available {
            return Err(DispatchError::new(
                "interaction_unavailable",
                "no interactive host is available to answer this control request",
            ));
        }
        let (kind, prompt) = match ready.decision.verdict {
            PermissionVerdict::ApprovalRequired => (
                ToolControlKind::ApprovalRequired,
                // wave-65 C2：审批请求的**中文可读**文案（含工具名；路径授权类才提路径），
                // 替代原 digest 文案 —— 宿主面板要给人看，digest 对用户无意义。
                // R3（F1）：文案与 `approvalKind` 一样按**成因**（`decision_source`）区分。
                approval_prompt_from_arguments(
                    &ready.decision.decision_source,
                    &ready.descriptor.identity.model_name,
                    &ready.final_arguments,
                ),
            ),
            PermissionVerdict::WaitingHost => (
                ToolControlKind::WaitingHost,
                // The Ask tool's own question is the user-facing prompt (phase-4 wiring P2-9):
                // surface `text`/`question`/`prompt` verbatim instead of a synthetic digest.
                ask_prompt_from_arguments(&ready.final_arguments).unwrap_or_else(|| {
                    format!(
                        "Tool `{}` ({}) requires host mediation. Final arguments digest: {}.",
                        ready.descriptor.identity.descriptor_id,
                        ready.descriptor.identity.model_name,
                        ready.final_args_digest
                    )
                }),
            ),
            _ => {
                return Err(DispatchError::new(
                    "internal",
                    "persist_pending_request called for a non-pending verdict",
                ))
            }
        };

        let now = self.clock.now_ms();
        let config = self.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let request_id = format!("control-{:012}", next_control_request_seq());
        let nonce = format!("nonce-{:012}", self.nonce_seq.fetch_add(1, Ordering::Relaxed));
        // Design Decision 5: an Ask (`waiting_host`) roundtrip persists as an `Interaction` request
        // (answered via `answer_control_request`); an approval persists as `Approval`. The kind is
        // derived from the verdict so the two control paths stay distinct (phase-4 wiring).
        let request_kind = match ready.decision.verdict {
            PermissionVerdict::ApprovalRequired => PendingControlRequestKind::Approval,
            PermissionVerdict::WaitingHost => PendingControlRequestKind::Interaction,
            _ => {
                return Err(DispatchError::new(
                    "internal",
                    "persist_pending_request called for a non-pending verdict",
                ))
            }
        };
        let pending = PendingControlRequest {
            request_id: request_id.clone(),
            request_kind,
            session_id: context.session_id.clone(),
            run_id: context.run_id.clone(),
            turn_id: context.turn_id.clone().unwrap_or_else(|| "unknown".to_string()),
            call_id: request.call_id.clone(),
            descriptor_snapshot_id: surface.registry.snapshot_id.clone(),
            descriptor_id: ready.descriptor.identity.descriptor_id.clone(),
            final_args_digest: ready.final_args_digest.clone(),
            policy_digest: ready.policy_digest.clone(),
            nonce,
            version: 1,
            expires_at_ms: now.saturating_add(config.control_request_expiry_ms),
            state: PendingControlRequestState::Pending,
            prompt: Some(prompt),
            // wave-65 C2：`Approval` 写结构化审批上下文（`approvalKind`/`tool`/`path`/`scope`），
            // 宿主面板据此还原越界路径；`Interaction`(Ask) 仍走 `ask_options_from_arguments`
            // （语义逐字不变）。R3（F1）：`approvalKind` 由**审批成因**派生，不再看实参形状。
            options: match ready.decision.verdict {
                PermissionVerdict::ApprovalRequired => approval_options_from_arguments(
                    &ready.decision.decision_source,
                    &ready.descriptor.identity.model_name,
                    &ready.final_arguments,
                ),
                _ => ask_options_from_arguments(&ready.final_arguments),
            },
            // Ask 的多选意图随请求一起持久化（宿主面板据此决定勾选语义）；审批恒为单选。
            multi_select: matches!(ready.decision.verdict, PermissionVerdict::WaitingHost)
                .then(|| ask_multi_select_from_arguments(&ready.final_arguments))
                .flatten(),
            intent: None,
        };
        // ADR 0074: an Ask is persisted state, not process memory. Persist the full CAS facts
        // (`version`, `nonce`) so `list_pending` works after a restart and a second instance can
        // reject replays. A persistence failure is logged but does not fail the dispatch: the
        // Ask still reaches the host through the in-memory mirror, and the host read path
        // (`list_pending_asks`) reports the degraded store instead of pretending success.
        if pending.request_kind == PendingControlRequestKind::Interaction {
            let store = self
                .ask_store
                .read().unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(store) = store {
                let record = persisted_ask_from_pending(&pending, now);
                if let Err(error) = store.upsert(&record) {
                    // Fail closed (contract §5/§7): an Ask that could not be persisted must not
                    // be announced as pending — the host would expose a question that no restart
                    // can recover. The caller sees a structured error instead.
                    eprintln!(
                        "[pony-agent] ask persistence: upsert of `{}` failed; failing the dispatch: \
                         {error}",
                        pending.request_id
                    );
                    return Err(DispatchError::new(
                        "ask_persist_failed",
                        format!(
                            "Ask `{}` could not be persisted to the session store: {error}",
                            pending.request_id
                        ),
                    ));
                }
            }
        }
        let _ = (cancellation, turn_cancelled);
        self.pending_requests
            .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(request_id.clone(), pending);
        Ok(ToolOutcome::pending(ToolControlOutcome { kind, request_id }))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Internal allow-branch execution helper forwarding preflighted dispatch context"
    )]
    fn execute_allow_branch(
        self: &Arc<Self>,
        descriptor: &ToolDescriptor,
        request: &ToolDispatchRequest,
        ready: &PreflightedChild,
        ledger: &Arc<BudgetLedger>,
        cancellation: &Arc<CancellationToken>,
        context: &DispatchContext,
        surface: &Arc<ToolSurfaceGeneration>,
        started: Instant,
        cancel_state: TurnCancelState,
    ) -> ToolOutcome {
        let is_plan_control_host = descriptor.identity.primitive_name
            == pony_protocol::tool_contract::TOOL_PLAN_CONTROL
            && context.host_control_available;
        let trimmed_session = context
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let prev_plan_state = is_plan_control_host
            .then(|| trimmed_session.as_deref().map(crate::plan_mode::plan_mode_state))
            .flatten();
        let handler_result =
            self.run_handler(request, ready, ledger, cancellation, context, surface);
        let cancelled = matches!(cancel_state, TurnCancelState::Cancelled)
            || context
                .turn_cancellation
                .as_ref()
                .is_some_and(|token| token.is_cancelled());
        let is_plan_review_pending = is_plan_control_host
            && matches!(
                &handler_result,
                Ok(out) if out.get("awaitingReview").and_then(Value::as_bool) == Some(true)
            );
        if !is_plan_review_pending {
            return self.finalize_execution(
                descriptor,
                request,
                handler_result,
                ledger,
                started,
                cancelled,
            );
        }
        if cancelled {
            if let (Some(sid), Some(prev)) = (trimmed_session.as_deref(), prev_plan_state) {
                crate::plan_mode::restore_state(sid, prev);
            }
            return DispatchError::cancelled("tool invocation cancelled")
                .into_outcome(&request.descriptor_id);
        }
        let out = handler_result.as_ref().expect("checked Ok above");
        match self.persist_plan_review_request(context, request, ready, surface, out) {
            Ok(outcome) => outcome,
            Err(error) => {
                if let (Some(sid), Some(prev)) = (trimmed_session.as_deref(), prev_plan_state) {
                    crate::plan_mode::restore_state(sid, prev);
                }
                error.into_outcome(&request.descriptor_id)
            }
        }
    }

    /// ExitPlanMode（P0）：方案校验与登记完成后，复用 Ask `WaitingHost` 通道持久化带
    /// `intent: plan_review` 的待审控制请求，挂起当前工具调用等待宿主审批。
    fn persist_plan_review_request(
        &self,
        context: &DispatchContext,
        request: &ToolDispatchRequest,
        ready: &PreflightedChild,
        surface: &ToolSurfaceGeneration,
        handler_output: &Value,
    ) -> Result<ToolOutcome, DispatchError> {
        let plan = handler_output
            .get("plan")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let plan_revision = handler_output
            .get("revision")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let normalized_session = context
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let now = self.clock.now_ms();
        let config = self.config.lock().expect("dispatcher config poisoned").clone();
        let request_id = format!("control-{:012}", next_control_request_seq());
        let nonce = format!("nonce-{:012}", self.nonce_seq.fetch_add(1, Ordering::Relaxed));
        let pending = PendingControlRequest {
            request_id: request_id.clone(),
            request_kind: PendingControlRequestKind::Interaction,
            session_id: normalized_session,
            run_id: context.run_id.clone(),
            turn_id: context.turn_id.clone().unwrap_or_else(|| "unknown".to_string()),
            call_id: request.call_id.clone(),
            descriptor_snapshot_id: surface.registry.snapshot_id.clone(),
            descriptor_id: ready.descriptor.identity.descriptor_id.clone(),
            final_args_digest: ready.final_args_digest.clone(),
            policy_digest: ready.policy_digest.clone(),
            nonce,
            version: 1,
            expires_at_ms: now.saturating_add(config.control_request_expiry_ms),
            state: PendingControlRequestState::Pending,
            prompt: Some(crate::plan_mode::plan_review_prompt(plan)),
            options: Some(json!([
                crate::plan_mode::PLAN_REVIEW_APPROVE,
                crate::plan_mode::PLAN_REVIEW_KEEP_PLANNING
            ])),
            multi_select: Some(false),
            intent: Some(crate::plan_mode::plan_review_intent(
                plan,
                &request.call_id,
                plan_revision,
            )),
        };
        let store = self
            .ask_store
            .read()
            .expect("dispatcher ask store poisoned")
            .clone();
        if let Some(store) = store {
            let record = persisted_ask_from_pending(&pending, now);
            if let Err(error) = store.upsert(&record) {
                eprintln!(
                    "[pony-agent] plan_review persistence: upsert of `{}` failed: {error}",
                    pending.request_id
                );
                return Err(DispatchError::new(
                    "ask_persist_failed",
                    format!(
                        "Plan review `{}` could not be persisted to the session store: {error}",
                        pending.request_id
                    ),
                ));
            }
        }
        self.pending_requests
            .lock()
            .expect("dispatcher pending requests poisoned")
            .insert(request_id.clone(), pending);
        Ok(ToolOutcome::pending(ToolControlOutcome {
            kind: ToolControlKind::WaitingHost,
            request_id,
        }))
    }

    /// Compare-and-swap control-request consumption. Rejects replay, expiry, cross-session,
    /// version/nonce, descriptor, source-version, and kind mismatches, then bumps the version so
    /// the same authorization can never be replayed.
    fn consume_control_request(
        &self,
        request_id: &str,
        authorization: &ControlRequestAuthorization,
        expected_kind: Option<PendingControlRequestKind>,
        target_state: PendingControlRequestState,
    ) -> Result<ControlRequestConsumed, String> {
        let now = self.clock.now_ms();
        let mut store = self
            .pending_requests
            .lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let request = store
            .get_mut(request_id)
            .ok_or_else(|| format!("unknown control request `{request_id}`"))?;
        if !request.can_consume(
            authorization.session_id.as_deref(),
            authorization.expected_version,
            &authorization.nonce,
            now,
        ) {
            return Err(format!(
                "control request `{request_id}` cannot be consumed: replay, expiry, cross-session, or version/nonce mismatch"
            ));
        }
        if let Some(expected_snapshot) = &authorization.expected_descriptor_snapshot_id {
            if request.descriptor_snapshot_id != *expected_snapshot {
                return Err(format!(
                    "control request `{request_id}` descriptor snapshot mismatch"
                ));
            }
        }
        if let Some(expected_descriptor) = &authorization.expected_descriptor_id {
            if request.descriptor_id != *expected_descriptor {
                return Err(format!("control request `{request_id}` descriptor mismatch"));
            }
        }
        if let Some(expected_digest) = &authorization.expected_final_args_digest {
            if request.final_args_digest != *expected_digest {
                return Err(format!(
                    "control request `{request_id}` final-arguments digest mismatch"
                ));
            }
        }
        if let Some(expected_digest) = &authorization.expected_policy_digest {
            if request.policy_digest != *expected_digest {
                return Err(format!("control request `{request_id}` policy digest mismatch"));
            }
        }
        if let Some(expected_kind) = expected_kind {
            if request.request_kind != expected_kind {
                return Err(format!("control request `{request_id}` kind mismatch"));
            }
        }
        request.state = target_state;
        request.version = request.version.saturating_add(1);
        let answer = authorization.answer.clone();
        let consumed = ControlRequestConsumed {
            request: request.clone(),
            answer,
        };
        drop(store);
        Ok(consumed)
    }

    fn emit(&self, record: &DispatchLifecycleRecord) {
        // Clone the observer list before iterating so a panicking or re-entrant observer cannot
        // poison the shared lock and brick every subsequent dispatch (phase-3 review P2-4).
        let observers = self
            .lifecycle_observers
            .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for observer in observers {
            observer.record(record);
        }
    }
}

/// `ChildDispatchRunner` bound to one published tool-surface generation.
///
/// The trait's `registry()` hands out a `&ToolRegistrySnapshot` (composites read descriptor facts
/// for conservative permission aggregation), which a swappable slot cannot lend out safely. The
/// runner therefore owns the pinned `Arc` of the generation it was created for, so children
/// resolve descriptors and handlers from **the same** generation — never a mix of old registry and
/// new handlers.
#[derive(Debug)]
pub struct PinnedSurfaceRunner {
    inner: Arc<Inner>,
    surface: Arc<ToolSurfaceGeneration>,
}

impl std::ops::Deref for PinnedSurfaceRunner {
    type Target = Inner;

    fn deref(&self) -> &Inner {
        self.inner.as_ref()
    }
}

impl PinnedSurfaceRunner {
    /// L3-B2：descriptor 解析必须用**钉住的代**，不能经 `Deref` 落到 `Inner` 的 live slot。
    ///
    /// 否则一次 publish 会让子调用「按新 descriptor 授权、跑钉住的旧 handler」——两个方向都是
    /// 撕裂。此 inherent 方法遮蔽 `Deref` 目标的同名方法。
    fn resolve_descriptor(&self, raw_name: &str) -> Option<ToolDescriptor> {
        Inner::resolve_descriptor_in(&self.surface, raw_name)
    }
}

impl ChildDispatchRunner for PinnedSurfaceRunner {
    fn preflight(
        &self,
        ctx: &ChildDispatchContext,
        request: &ChildDispatchRequest,
    ) -> Result<PreflightedChild, DispatchError> {
        let descriptor = self
            .resolve_descriptor(&request.descriptor_id)
            .ok_or_else(|| {
                DispatchError::new(
                    "unknown_descriptor",
                    format!("unknown tool descriptor `{}`", request.descriptor_id),
                )
            })?;
        let descriptor_id = descriptor.identity.descriptor_id.clone();
        if ctx.lineage.contains(&descriptor_id) {
            return Err(DispatchError::new(
                "child_cycle",
                format!(
                    "child descriptor `{descriptor_id}` is already present in the dispatch lineage; cycles are forbidden"
                ),
            ));
        }
        // Defense-in-depth: the parent descriptor is always the last element of the lineage
        // (pushed when the composite child context was created), so a self-dispatch is caught by
        // the `child_cycle` check above. This branch is retained as a redundant guard in case a
        // future context-construction change stops including the parent in the lineage.
        if descriptor_id == ctx.parent_descriptor_id {
            return Err(DispatchError::new(
                "child_self_recursion",
                format!("child descriptor `{descriptor_id}` may not dispatch itself"),
            ));
        }
        if !ctx.allowed_child_ids.contains(&descriptor_id) {
            return Err(DispatchError::new(
                "child_not_allowed",
                format!(
                    "descriptor `{descriptor_id}` is not an allowed child of `{}`",
                    ctx.parent_descriptor_id
                ),
            ));
        }
        let max_depth = self
            .config
            .lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .max_composite_depth;
        if ctx.depth.saturating_add(1) > max_depth {
            return Err(DispatchError::new(
                "child_depth_exceeded",
                format!(
                    "maximum child dispatch depth of {max_depth} exceeded at `{descriptor_id}`"
                ),
            ));
        }

        self.preflight_descriptor(
            &InvocationOrigin::Child,
            &ctx.context,
            &ToolDispatchRequest {
                origin: InvocationOrigin::Child,
                descriptor_id: request.descriptor_id.clone(),
                call_id: request.call_id.clone(),
                arguments: request.arguments.clone(),
            },
            &descriptor,
        )
    }

    #[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
    #[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
    fn execute_primitive(
        &self,
        ctx: &ChildDispatchContext,
        request: &ChildDispatchRequest,
        ready: PreflightedChild,
    ) -> ToolOutcome {
        if is_child_cancelled(ctx) {
            return DispatchError::cancelled("tool invocation cancelled")
                .into_outcome(&request.descriptor_id);
        }
        if let Err(error) = check_budget_gates(&ctx.cancellation, &ctx.ledger, ctx.clock.as_ref())
        {
            return error.into_outcome(&request.descriptor_id);
        }
        if let Err(message) = ctx.ledger.reserve_call() {
            return DispatchError::new("budget_exhausted", message).into_outcome(&request.descriptor_id);
        }
        let started = Instant::now();
        let _concurrency = match ctx.ledger.begin_execution() {
            Ok(guard) => guard,
            Err(message) => {
                return DispatchError::new("budget_exhausted", message).into_outcome(&request.descriptor_id);
            }
        };
        // Pinned generation: the child must run against the handlers of the surface it was
        // authorized in, never a handler published after its authorization.
        let Some(handler) = self
            .surface
            .handlers
            .get(&ready.descriptor.identity.descriptor_id)
            .cloned()
        else {
            return DispatchError::new(
                "no_handler_registered",
                format!(
                    "no primitive handler registered for `{}`",
                    ready.descriptor.identity.descriptor_id
                ),
            )
            .into_outcome(&request.descriptor_id);
        };
        let handler_result = handler
            .execute(&PrimitiveToolHandlerRequest::from_dispatch_context(
                ready.descriptor.identity.descriptor_id.clone(),
                ready.final_arguments.clone(),
                &ctx.context,
            ))
            .map_err(handler_failure);
        if is_child_cancelled(ctx) {
            return match handler_result {
                Err(error) if error.cancelled => error.into_outcome(&request.descriptor_id),
                _ => DispatchError::cancelled("tool invocation cancelled")
                    .into_outcome(&request.descriptor_id),
            };
        }
        match handler_result {
            Ok(value) => {
                let output = render_output(&value);
                if let Err(message) = ctx.ledger.reserve_bytes(output.len() as u64) {
                    return DispatchError::new("output_budget_exceeded", message)
                        .into_outcome(&request.descriptor_id);
                }
                ToolOutcome::from_legacy_result(ToolResult {
                    tool_name: ready.descriptor.identity.model_name.clone(),
                    status: "ok".to_string(),
                    output,
                    duration_ms: started.elapsed().as_millis() as u64,
                    images: Vec::new(),
                })
            }
            Err(error) => error.into_outcome(&request.descriptor_id),
        }
    }

    fn persist_pending(
        &self,
        ctx: &ChildDispatchContext,
        request: &ChildDispatchRequest,
        ready: PreflightedChild,
    ) -> ToolOutcome {
        let top_request = ToolDispatchRequest {
            origin: InvocationOrigin::Child,
            descriptor_id: request.descriptor_id.clone(),
            call_id: request.call_id.clone(),
            arguments: ready.final_arguments.clone(),
        };
        let turn_cancellation = ctx.context.turn_cancellation.clone();
        let turn_cancelled = move || {
            turn_cancellation
                .as_ref()
                .is_some_and(|token| token.is_cancelled())
        };
        match self.persist_pending_request(
            &ctx.context,
            &top_request,
            &ready,
            &self.surface,
            &ctx.cancellation,
            &turn_cancelled,
        ) {
            Ok(outcome) => outcome,
            Err(error) => error.into_outcome(&request.descriptor_id),
        }
    }

    fn composite_handler(&self, descriptor_id: &str) -> Option<Arc<dyn CompositeToolHandler>> {
        Inner::get_composite_handler(self, descriptor_id)
    }

    fn allowed_children_for(&self, descriptor: &ToolDescriptor) -> BTreeSet<String> {
        Inner::allowed_children_for(self, descriptor)
    }

    fn registry(&self) -> &ToolRegistrySnapshot {
        // Pinned generation: never a mix of a new registry with old handlers.
        self.surface.registry.as_ref()
    }

    fn emit(&self, record: &DispatchLifecycleRecord) {
        Inner::emit(self, record);
    }
}

// ─────────────────────────────────────────────────────────────────────────────────────────────
// Shared helpers
// ─────────────────────────────────────────────────────────────────────────────────────────────

#[expect(clippy::too_many_arguments, reason = "explicit parameter list preserves stable internal/public call-site contract")]
pub fn build_lifecycle_record(
    descriptor_id: String,
    call_id: String,
    parent_call_id: Option<String>,
    origin: InvocationOrigin,
    depth: u32,
    outcome: &ToolOutcome,
    decision: Option<&PermissionDecision>,
    final_args_digest: String,
    elapsed_ms: u64,
) -> DispatchLifecycleRecord {
    let phase = if outcome.control_outcome.is_some() {
        DispatchLifecyclePhase::ControlPending
    } else {
        match outcome.execution_status {
            ToolExecutionStatus::Ok => DispatchLifecyclePhase::Completed,
            ToolExecutionStatus::Cancelled => DispatchLifecyclePhase::Cancelled,
            ToolExecutionStatus::Error => DispatchLifecyclePhase::Failed,
        }
    };
    DispatchLifecycleRecord {
        descriptor_id,
        call_id,
        parent_call_id,
        origin,
        depth,
        phase,
        decision: decision.map(|item| item.verdict.clone()),
        decision_source: decision.map(|item| item.decision_source.clone()),
        execution_status: Some(outcome.execution_status.clone()),
        control_outcome: outcome.control_outcome.clone(),
        final_args_digest,
        error_code: outcome_error_code(outcome),
        elapsed_ms,
    }
}

fn outcome_error_code(outcome: &ToolOutcome) -> Option<String> {
    outcome
        .result
        .as_ref()
        .and_then(|result| serde_json::from_str::<Value>(&result.output).ok())
        .and_then(|value| {
            value
                .get("error")
                .and_then(|error| error.get("code"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
}

pub fn deny_outcome(tool_name: &str, ready: &PreflightedChild) -> ToolOutcome {
    let reason = ready
        .decision
        .reason
        .as_deref()
        .unwrap_or("declared policy forbids this invocation");
    // W36 / PA-141（C-141-6）：宿主审批闸门的 Deny 单独路由为
    // `plan_execution_approval_required`，不改变既有 `permission_denied` 语义。
    let code = if ready.decision.decision_source == "plan_execution_approval_gate" {
        "plan_execution_approval_required"
    } else {
        "permission_denied"
    };
    DispatchError::new(
        code,
        format!(
            "permission denied for `{}`: {reason} (decision source: {})",
            ready.descriptor.identity.descriptor_id, ready.decision.decision_source
        ),
    )
    .into_outcome(tool_name)
}

pub fn render_output(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_string();
    }
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

const MAX_TOOL_RESULT_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// Decouple `view_image` multimodal payloads from `ToolResult.output`:
/// - Only inspects `view_image` outputs (avoiding accidental promotion of unrelated JSON).
/// - Strips raw `bytes` integer arrays from the text output so `output` stays tiny metadata.
/// - For reference-only `view_image` calls (`bytes: None`, non-truncated, within cap), reads the
///   bounded image file directly (rejecting symlinks) so vision providers receive `ToolResult.images`.
/// - On oversized or unreadable images, degrades cleanly to metadata plus `imageWarning`.
fn extract_view_image_payload(
    model_name: &str,
    descriptor_id: &str,
    value: &Value,
) -> (Value, Vec<pony_protocol::tool_types::ToolResultImage>) {
    let is_view_image = model_name == pony_protocol::tool_contract::TOOL_VIEW_IMAGE
        || descriptor_id == "pony.tool.view_image";
    if !is_view_image {
        return (value.clone(), Vec::new());
    }
    let mut sanitized = value.clone();
    if let Some(obj) = sanitized.as_object_mut() {
        obj.remove("bytes");
    }
    let Ok(mut artifact) =
        serde_json::from_value::<crate::image_artifact::ImageArtifact>(value.clone())
    else {
        return (sanitized, Vec::new());
    };
    if !artifact.mime_type.starts_with("image/") {
        return (sanitized, Vec::new());
    }
    let warning = if artifact.bytes.is_some() {
        if artifact.truncated
            || artifact
                .bytes
                .as_ref()
                .is_some_and(|b| b.len() > MAX_TOOL_RESULT_IMAGE_BYTES)
        {
            artifact.bytes = None;
            Some(format!(
                "image exceeds {MAX_TOOL_RESULT_IMAGE_BYTES} byte limit or dimension cap; omitted from multimodal attachment"
            ))
        } else {
            None
        }
    } else if artifact.truncated {
        Some("image truncated by dimension or byte limit; omitted from multimodal attachment".to_string())
    } else if artifact.bytes_len > u64::try_from(MAX_TOOL_RESULT_IMAGE_BYTES).unwrap_or(u64::MAX) {
        Some(format!(
            "image size ({} bytes) exceeds {MAX_TOOL_RESULT_IMAGE_BYTES} byte limit; omitted from multimodal attachment",
            artifact.bytes_len
        ))
    } else {
        match read_bounded_image_bytes(std::path::Path::new(&artifact.path), MAX_TOOL_RESULT_IMAGE_BYTES) {
            Ok(bytes) => {
                artifact.bytes = Some(bytes);
                None
            }
            Err(reason) => Some(format!("image omitted from multimodal attachment: {reason}")),
        }
    };
    let images = crate::image_artifact::build_tool_result_image(&artifact, MAX_TOOL_RESULT_IMAGE_BYTES)
        .into_iter()
        .collect();
    if let (Some(msg), Some(obj)) = (warning, sanitized.as_object_mut()) {
        obj.insert("imageWarning".to_string(), Value::String(msg));
    }
    (sanitized, images)
}

fn read_bounded_image_bytes(path: &std::path::Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("stat failed: {e}"))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err("not a regular file".to_string());
    }
    let file = std::fs::File::open(path).map_err(|e| format!("open failed: {e}"))?;
    let mut buf = Vec::new();
    file.take(u64::try_from(max_bytes).unwrap_or(u64::MAX).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("read failed: {e}"))?;
    if buf.len() > max_bytes {
        return Err(format!("exceeds {max_bytes} byte limit"));
    }
    Ok(buf)
}

/// Surface the Ask tool's user-facing question verbatim (phase-4 wiring P2-9). Recognizes the
/// common argument keys `text`/`question`/`prompt`; falls back to `None` so the caller uses a
/// synthetic digest prompt.
fn ask_prompt_from_arguments(arguments: &Value) -> Option<String> {
    for key in ["text", "question", "prompt"] {
        if let Some(value) = arguments.get(key).and_then(Value::as_str) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Extract an `options` array from Ask arguments if the model supplied one.
fn ask_options_from_arguments(arguments: &Value) -> Option<Value> {
    match arguments.get("options") {
        Some(Value::Array(items)) if !items.is_empty() => Some(Value::Array(items.clone())),
        _ => None,
    }
}

/// 模型在 Ask 实参里声明的**多选**意图（`multiSelect`）：只认结构化布尔 `true`；
/// 缺失 / `false` / 字符串 `"true"` ⇒ 单选（猜宽松会让单选问题变成可勾多项，用户能提交模型没预期的组合）。
fn ask_multi_select_from_arguments(arguments: &Value) -> Option<bool> {
    matches!(arguments.get("multiSelect"), Some(Value::Bool(true))).then_some(true)
}

/// wave-65 C2：审批请求的**原始**目标路径（模型给的 `path` / `filePath` / `file_path`）。
///
/// 返回的是**未经归一化**的原始字符串：审批面板要展示、批准时 `authorize_path` 要按同一个
/// 路径写 read 作用域授权，任何改写都会让「展示的路径」与「被授权的路径」不一致。
fn approval_path_from_arguments(arguments: &Value) -> Option<&str> {
    for key in ["path", "filePath", "file_path"] {
        if let Some(value) = arguments.get(key).and_then(Value::as_str) {
            if !value.trim().is_empty() {
                return Some(value);
            }
        }
    }
    None
}

/// wave-65 R3（F1）：**路径授权门禁**的成因码（`GovernedPolicyEvaluator` 唯一产生它的分支）。
const PATH_PERMISSION_DECISION_SOURCE: &str = "path_permission_requires_authorization";

/// wave-65 R3（F1）：`approvalKind` **只由审批成因派生**（其余成因一律 `"approval"`）。
///
/// 为什么**禁止**再按「实参里有没有 `path` 键」派生：审批成因与实参形状是两件事 ——
/// `tool_rule_ask` / `external_requires_approval` 的工具同样可能带 `path` 实参，一旦被误标成
/// `path_authorization`：① runtime 会把这类挂起判为**可恢复** ⇒ 「批准 → 续轮 → 再审批」死循环；
/// ② 该 path 若不是可读的真实路径，`authorize_path` 的 canonicalize 必败 ⇒ `approve` 永不执行。
fn approval_kind_from_decision_source(decision_source: &str) -> &'static str {
    if decision_source.trim() == PATH_PERMISSION_DECISION_SOURCE {
        "path_authorization"
    } else {
        "approval"
    }
}

/// wave-65 C2：审批请求的**结构化上下文**（宿主面板/审批链路据此还原工具与越界路径）。
///
/// 形状冻结于契约 §2 C2（R3 修订）：
/// `{"approvalKind":<成因>,"tool":<model 名>,"path":<原始 path>,"scope":"read"}`；
/// 非路径授权类成因（`approvalKind == "approval"`）**不带 `path` 键**（R3：避免 TUI 把规则类
/// 审批的 path 实参当成待授权路径），故为 `{"approvalKind":"approval","tool":<model 名>}`。
#[expect(clippy::unnecessary_wraps, reason = "保留 Result/Option 返回契约以与同族调用点及错误处理路径一致")]
fn approval_options_from_arguments(
    decision_source: &str,
    tool_name: &str,
    arguments: &Value,
) -> Option<Value> {
    let kind = approval_kind_from_decision_source(decision_source);
    Some(match (kind, approval_path_from_arguments(arguments)) {
        ("path_authorization", Some(path)) => json!({
            "approvalKind": "path_authorization",
            "tool": tool_name,
            "path": path,
            "scope": "read",
        }),
        // 成因声称路径门禁却取不到 path 实参：生产不可达（该成因只在有 path 时产生），
        // 但这里**降级为普通审批**（fail-closed）—— 绝不让一条「无 path 的 path_authorization」
        // 进入可恢复分支，否则续轮必再审批。
        _ => json!({
            "approvalKind": "approval",
            "tool": tool_name,
        }),
    })
}

/// wave-65 C2：审批请求的**中文可读**文案（宿主面板给人看）。
///
/// 为什么不用 digest 文案：`final_args_digest` 对用户毫无信息量；digest 仍保留在
/// `PendingControlRequest::final_args_digest`（CAS 真值），只是不再上屏。
/// 为什么不再重复工具名：工具身份是**结构化字段**（`options.tool` / `descriptorId`），
/// 面板标题单独渲染；正文只回答「为什么需要审批」，同一事实不写两遍。
/// R3：文案按**成因**区分 —— 规则/外部审批说「需要审批」，不能谎报成「工作区外路径」。
fn approval_prompt_from_arguments(
    decision_source: &str,
    _tool_name: &str,
    arguments: &Value,
) -> String {
    match (
        approval_kind_from_decision_source(decision_source),
        approval_path_from_arguments(arguments),
    ) {
        ("path_authorization", Some(path)) => format!("读取工作区外路径：{path}"),
        // 成因声称路径门禁却取不到 path 实参：与 `approval_options_from_arguments` 的降级
        // 保持同步（那条也会降级为 `approvalKind:"approval"`），文案因此**不再**声称
        // 「工作区外路径」—— 否则文案与 `approvalKind` 互相矛盾，用户会按错误的信息去排障。
        _ => "该工具调用需要审批后才能执行（策略或外部来源要求）。".to_string(),
    }
}

fn stable_digest(value: &Value) -> String {
    let canonical = serde_json::to_string(value).unwrap_or_default();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in canonical.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn policy_payload(descriptor: &ToolDescriptor, decision: &PermissionDecision) -> Value {
    let scopes = descriptor
        .permission_declaration
        .scopes
        .iter()
        .map(|scope| match scope {
            ToolPermissionScope::WorkspaceRead => "workspace.read",
            ToolPermissionScope::WorkspaceWrite => "workspace.write",
            ToolPermissionScope::WorkspaceExecute => "workspace.execute",
            ToolPermissionScope::CapabilityDiscovery => "capability.discovery",
        })
        .collect::<Vec<_>>();
    let verdict = match decision.verdict {
        PermissionVerdict::Allow => "allow",
        PermissionVerdict::Deny => "deny",
        PermissionVerdict::ApprovalRequired => "approval_required",
        PermissionVerdict::WaitingHost => "waiting_host",
    };
    json!({
        "scopes": scopes,
        "requires_approval": descriptor.permission_declaration.requires_approval,
        "host_mediated": descriptor.permission_declaration.host_mediated,
        "approval_mode": descriptor.permission_declaration.approval_mode,
        "decision_source": decision.decision_source,
        "verdict": verdict,
    })
}

/// Minimal JSON Schema validator sufficient for the descriptor input schemas: object type,
/// required properties, per-property type checks, array items, and `additionalProperties`.
/// Deliberately shallow (depth-capped) and fail closed.
fn validate_against_schema(value: &Value, schema: &Value, path: &str, depth: usize) -> Result<(), String> {
    if depth > 16 {
        return Err(format!(
            "argument schema validation exceeded maximum depth at `{path}`"
        ));
    }
    let Some(schema_object) = schema.as_object() else {
        // An absent or non-object schema imposes no constraints.
        return Ok(());
    };
    match schema_object.get("type").and_then(Value::as_str) {
        None => {
            if schema_object.contains_key("properties") {
                validate_object_arguments(value, schema, path, depth)
            } else {
                Ok(())
            }
        }
        Some("object") => validate_object_arguments(value, schema, path, depth),
        Some("string") => {
            if value.is_string() {
                Ok(())
            } else {
                Err(format!("argument at `{path}` must be a string"))
            }
        }
        // T2-A 三态契约（硬门，逻辑不动）：integer 分支只看类型——浮点/字符串/bool
        // 在此直接 `invalid_arguments`；负整数（`as_i64` 成功）过门进入 parser，
        // 由 `parse_start_line_arg` 判为 `Invalid` 并回退到 1 + 留痕（direct-call
        // 全类型同理，不过此门）。
        Some("integer") => {
            if value.as_i64().is_some() || value.as_u64().is_some() {
                Ok(())
            } else {
                Err(format!("argument at `{path}` must be an integer"))
            }
        }
        Some("number") => {
            if value.is_number() {
                Ok(())
            } else {
                Err(format!("argument at `{path}` must be a number"))
            }
        }
        Some("boolean") => {
            if value.is_boolean() {
                Ok(())
            } else {
                Err(format!("argument at `{path}` must be a boolean"))
            }
        }
        Some("array") => {
            let Some(array_items) = value.as_array() else {
                return Err(format!("argument at `{path}` must be an array"));
            };
            if let Some(items) = schema_object.get("items") {
                for (index, item) in array_items.iter().enumerate() {
                    validate_against_schema(item, items, &format!("{path}[{index}]"), depth + 1)?;
                }
            }
            Ok(())
        }
        Some("null") => {
            if value.is_null() {
                Ok(())
            } else {
                Err(format!("argument at `{path}` must be null"))
            }
        }
        Some(other) => Err(format!(
            "unsupported argument schema type `{other}` at `{path}`"
        )),
    }
}

fn validate_object_arguments(
    value: &Value,
    schema: &Value,
    path: &str,
    depth: usize,
) -> Result<(), String> {
    let Some(object) = value.as_object() else {
        return Err(format!("arguments at `{path}` must be an object"));
    };
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for entry in required {
            let name = entry
                .as_str()
                .ok_or_else(|| format!("schema `required` entry at `{path}` must be a string"))?;
            if object.get(name).is_none_or(Value::is_null) {
                return Err(format!("missing required argument `{name}` at `{path}`"));
            }
        }
    }
    let properties = schema.get("properties").and_then(Value::as_object);
    if let Some(properties) = properties {
        for (name, property_value) in object {
            if let Some(property_schema) = properties.get(name) {
                validate_against_schema(
                    property_value,
                    property_schema,
                    &format!("{path}.{name}"),
                    depth + 1,
                )?;
            }
        }
    }
    if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
        let Some(properties) = properties else {
            return Err(format!(
                "arguments at `{path}` contain properties but the schema forbids additional properties"
            ));
        };
        for name in object.keys() {
            if !properties.contains_key(name) {
                return Err(format!(
                    "unexpected argument `{name}` at `{path}` (schema forbids additional properties)"
                ));
            }
        }
    }
    Ok(())
}


/// Project a live `PendingControlRequest` onto the durable Ask record (ADR 0074).
///
/// `created_at_ms` is the dispatch clock's wall clock, used for display/ordering only — the record
/// deliberately carries no deadline.
fn persisted_ask_from_pending(
    pending: &PendingControlRequest,
    created_at_ms: u64,
) -> PersistedAsk {
    PersistedAsk {
        request_id: pending.request_id.clone(),
        version: pending.version,
        nonce: pending.nonce.clone(),
        session_id: pending
            .session_id
            .clone()
            .unwrap_or_else(|| "default".to_string()),
        run_id: pending.run_id.clone(),
        turn_id: pending.turn_id.clone(),
        call_id: pending.call_id.clone(),
        kind: pending.request_kind.clone(),
        prompt: pending.prompt.clone().unwrap_or_default(),
        options: persisted_ask_options(pending.options.as_ref()),
        multi_select: pending.multi_select.unwrap_or(false),
        intent: pending.intent.clone(),
        state: pony_storage::ask_persistence::AskLifecycleState::Pending,
        created_at_ms,
        answered_at_ms: None,
    }
}

/// Persisted Ask options are the production `string[]` schema; a `{label, description}` array is
/// flattened to its labels so the durable record keeps one shape.
fn persisted_ask_options(options: Option<&Value>) -> Vec<String> {
    match options {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.clone()),
                Value::Object(map) => map
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Process-unique, collision-resistant control-request sequence.
///
/// The request id is the **persisted** Ask identity (`pending_asks.request_id` is the CAS key, ADR
/// 0074), so it must be unique across processes and across dispatcher instances in one process. A
/// plain per-dispatcher counter restarts at 0 (TUI + desktop, parent/child dispatchers, or parallel
/// tests sharing one `sessions.db`), which would let one session's answer CAS land on another
/// session's Ask. The seed mixes the wall clock with the pid; the global counter keeps ids unique
/// within the process. Shape stays `control-<digits>` (opaque to hosts).
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
#[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
fn next_control_request_seq() -> u64 {
    static GLOBAL_SEQ: AtomicU64 = AtomicU64::new(0);
    static SEED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    const MODULUS: u64 = 1_000_000_000_000;
    let seed = *SEED.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0);
        (nanos ^ (u64::from(std::process::id()).rotate_left(32))) % MODULUS
    });
    (seed + GLOBAL_SEQ.fetch_add(1, Ordering::Relaxed)) % MODULUS
}

/// wave-65 R3（F1）单测：`approvalKind` **只由审批成因派生**，与实参形状脱钩。
///
/// 复现的缺陷：旧实现按「实参里有没有 path 键」判定 ⇒ `tool_rule_ask` /
/// `external_requires_approval` 只要实参带 path 就被误标成 `path_authorization`，
/// 于是被 runtime 判为可恢复（批准→续轮→再审批死循环），或 `authorize_path` 必败使 approve 永不执行。
#[cfg(test)]
#[path = "dispatcher_tests.rs"]
mod tests;

#[derive(Clone, Copy, Debug)]
enum TurnCancelState {
    Active,
    Cancelled,
}
