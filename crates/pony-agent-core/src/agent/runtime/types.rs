use super::{Deserialize, Serialize, Value, tool_error_from_output, CapabilityFailureKind, canonical_tool_name, ProviderReasoningEffort, TurnHistoryMessage, TurnInputImage, BuildContextObservation, TurnTraceStep, TraceTimelineEntry, TurnToolActivity, ProviderCallCacheRecord, HookTraceRecord, ToolCall, ModelHopTraceContent, ProviderResponse, ProviderDecision, GraphDecision, PendingControlRequest};

pub(super) fn is_out_of_scope_tool_result(tool_result: &crate::agent::tools::ToolResult) -> bool {
    let parsed = serde_json::from_str::<Value>(&tool_result.output).unwrap_or(Value::Null);
    if let Some(error) = tool_error_from_output(tool_result.status.as_str(), &parsed) {
        if error.kind == "out_of_scope" {
            return true;
        }
        if error.message.contains("只允许访问当前工作区内的相对路径") {
            return true;
        }
    }
    false
}


pub(super) fn tool_result_failure_kind(
    tool_result: &crate::agent::tools::ToolResult,
) -> Option<CapabilityFailureKind> {
    let parsed = serde_json::from_str::<Value>(&tool_result.output).unwrap_or(Value::Null);
    if let Some(error) = parsed.get("error") {
        // Bug B 修复：成功 ToolResult 的 output JSON 出厂即带 `"error": null` 占位，
        // `parsed.get("error")` 对 null 值同样返回 Some(Value::Null)；个别调用方还可能
        // 输出 `"error": ""` 空串。二者都视为"无错误"，跳过失败归类继续走 status 判定，
        // 避免成功调用被误分类为 InvocationFailed（UI 显示"调用失败"并误导模型重试）。
        // 仅当 error 为真实对象时才进入失败归类；out_of_scope 特判保持原逻辑。
        if !error.is_null() && error.as_str() != Some("") {
            let kind = error
                .get("kind")
                .or_else(|| error.get("code"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if tool_result.status == "error" && kind == "control_outcome_pending" {
                return None;
            }
            if kind == "out_of_scope" {
                return Some(CapabilityFailureKind::OutOfScope);
            }
            return Some(CapabilityFailureKind::InvocationFailed);
        }
    }

    if tool_result.status == "ok" {
        if parsed.get("status").and_then(Value::as_str) == Some("partial") {
            if let Some(first_error) = parsed
                .get("summary")
                .and_then(|summary| summary.get("firstError"))
                .and_then(Value::as_object)
            {
                let kind = first_error
                    .get("kind")
                    .or_else(|| first_error.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if kind == "out_of_scope" {
                    return Some(CapabilityFailureKind::OutOfScope);
                }
                return Some(CapabilityFailureKind::InvocationFailed);
            }
        }
        return None;
    }

    Some(CapabilityFailureKind::InvocationFailed)
}


pub(super) fn is_registry_resource_tool_name(name: &str) -> bool {
    matches!(canonical_tool_name(name), Some("mcp_resource_read"))
}


pub(super) fn is_registry_tool_search_name(name: &str) -> bool {
    matches!(canonical_tool_name(name), Some("tool_search"))
}


// wave-56：补 `Serialize`（additive）——契约快照门禁需要把入参形状纳入序列化校验；
// 反序列化语义（camelCase + 各字段 `#[serde(default)]`）保持不变。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnInput {
    pub message: String,
    pub display_message: Option<String>,
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
    pub reasoning_effort: Option<ProviderReasoningEffort>,
    pub workspace_mode: Option<String>,
    #[serde(default)]
    pub tool_authorization_mode: Option<String>,
    pub session_id: Option<String>,
    pub node_id: Option<String>,
    #[serde(default)]
    pub history: Vec<TurnHistoryMessage>,
    #[serde(default)]
    pub images: Vec<TurnInputImage>,
    /// Workspace 归属（PA-079）：携带时在会话首次持久化时盖章。
    #[serde(default)]
    pub workspace_id: Option<String>,
    /// Agent Harness 运行模式覆写（`standard` | `minimal`；缺省回退会话覆盖与全局设置）。
    #[serde(default)]
    pub harness_mode: Option<pony_protocol::harness_mode::HarnessMode>,
}


#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnResult {
    pub event_id: Option<String>,
    pub event_type: Option<String>,
    pub event_version: Option<String>,
    pub sequence: Option<u64>,
    pub emitted_at_ms: Option<u64>,
    pub phase: String,
    pub provider_requested_name: String,
    pub provider_name: String,
    pub provider_protocol: String,
    pub provider_model: String,
    pub provider_source: String,
    pub provider_mode: String,
    pub fallback_reason: Option<String>,
    pub build_context_observation: Option<BuildContextObservation>,
    pub input_tokens: Option<u64>,
    pub cache_hit_input_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub first_token_latency_ms: Option<u64>,
    pub turn_duration_ms: Option<u64>,
    pub user_message: String,
    pub assistant_message: String,
    pub trace_steps: Vec<TurnTraceStep>,
    pub trace_timeline: Vec<TraceTimelineEntry>,
    pub tool_activities: Vec<TurnToolActivity>,
    pub provider_call_records: Vec<ProviderCallCacheRecord>,
    pub hook_trace_records: Vec<HookTraceRecord>,
    pub session_summary: String,
}


pub use pony_protocol::turn_stream_types::TurnStreamEvent;

pub(super) const CANCELLED_TURN_MESSAGE: &str = crate::agent::session::CANCELLED_TURN_SENTINEL;

pub(super) const HOOK_FAILTURN_HANDLED_SENTINEL: &str = "__hook_failturn_handled__";


#[derive(Clone)]
pub(super) struct ToolTurnHopRecord {
    pub(super) assistant_message: Option<Value>,
    pub(super) assistant_output_text: String,
    pub(super) assistant_reasoning_content: Option<String>,
    pub(super) assistant_reasoning_content_value: Option<Value>,
    pub(super) tool_call: ToolCall,
    pub(super) tool_result: crate::agent::tools::ToolResult,
}


pub(super) fn model_hop_trace_contents(hop_records: &[ToolTurnHopRecord]) -> Vec<ModelHopTraceContent> {
    hop_records
        .iter()
        .map(|hop| ModelHopTraceContent {
            text: hop.assistant_output_text.clone(),
            reasoning_content: hop.assistant_reasoning_content.clone(),
        })
        .collect()
}


pub(super) fn model_hop_trace_contents_with_current(
    hop_records: &[ToolTurnHopRecord],
    current_text: &str,
    current_reasoning: Option<&str>,
) -> Vec<ModelHopTraceContent> {
    let mut contents = model_hop_trace_contents(hop_records);
    contents.push(ModelHopTraceContent {
        text: current_text.to_string(),
        reasoning_content: current_reasoning.map(str::to_string),
    });
    contents
}


pub(super) struct RecoveredToolFollowup {
    pub(super) response: ProviderResponse,
    pub(super) provider_call_record: ProviderCallCacheRecord,
}


pub(crate) struct HookDispatchOutcome {
    pub(super) trace_records: Vec<HookTraceRecord>,
    pub(super) fail_turn_error: Option<String>,
}


pub(crate) struct CapabilityMediationDispatchOutcome {
    pub(super) arguments: Value,
    pub(super) trace_records: Vec<HookTraceRecord>,
    pub(super) blocked_error: Option<String>,
    pub(super) fail_turn_error: Option<String>,
}


pub(crate) struct PlannerDispatchOutcome {
    pub(super) decision: Option<ProviderDecision>,
    pub(super) selected_tool_call: Option<ToolCall>,
    pub(super) trace_records: Vec<HookTraceRecord>,
    pub(super) blocked_error: Option<String>,
    pub(super) fail_turn_error: Option<String>,
}


#[derive(Debug)]
pub struct PlannerGraphDecisionDispatchOutcome {
    pub decision: GraphDecision,
    pub trace_records: Vec<HookTraceRecord>,
}


pub(crate) struct GraphDecisionDispatchOutcome {
    pub(super) decision: GraphDecision,
    pub(super) trace_records: Vec<HookTraceRecord>,
    pub(super) blocked_error: Option<String>,
    pub(super) fail_turn_error: Option<String>,
}


pub(super) struct NormalizedToolDirective {
    /// `None` 表示上游空洞工具调用已被丢弃，本轮按纯文本继续。
    pub(super) tool_call: Option<ToolCall>,
    pub(super) assistant_message: Option<Value>,
    pub(super) output_text: String,
}


/// Turn-level invocation facts for Ask control-request persistence (design.md Decision 5,
/// PA-076 P1-1). The control plane sets these before each graph-run turn so a persisted
/// `PendingControlRequest` is bound to the real session/run/turn; plain `run_turn` calls apply
/// the input's session with `None` run/turn facts.
#[derive(Clone, Debug, Default)]
pub struct RunTurnFacts {
    pub run_id: Option<String>,
    pub turn_id: Option<String>,
    pub workspace_root: Option<String>,
    /// O4（2026-11-27）：本轮的**结构化权威类别**，由宿主在构造本轮事实时写入。
    ///
    /// `None` ⇒ 宿主未声明，运行时回落文案嗅探（`is_goal_round_prompt`）以保持既有行为；
    /// `Some` ⇒ **权威优先**，不再看文案。Ask/审批恢复轮必须显式写
    /// `AskResume` / `ApprovalResume`，否则会被文案嗅探误判为人类直发轮
    /// （审核报告 P1-1：恢复轮拿到 `create_goal` / `pause` / `edit` / `resume` 权威）。
    pub turn_kind: Option<crate::agent::dispatcher::TurnKind>,
}


/// `TurnResult.phase` value for a turn paused on a control outcome (Ask pending). The host must
/// answer the persisted `PendingControlRequest` before the run resumes; the runtime never feeds a
/// `control_outcome_pending` result to the provider as a follow-up.
pub const SUSPENDED_TURN_PHASE: &str = "suspended";


/// Runtime-internal snapshot of a suspended Ask turn: the persisted pending request the host must
/// answer and whether the graph run was bound to `WaitingUser`.
pub(super) struct ToolTurnSuspension {
    pub(super) pending_request: Option<PendingControlRequest>,
    pub(super) bound_run_id: Option<String>,
}


/// 子智能体/队友的工具面裁剪策略（Prompt 暴露 + 执行入口双重守门）。
///
/// 规则（单调递减、fail-closed）：
/// - `denied_tools` 优先级高于 `allowed_tools`：命中任一禁止项即拒绝；
/// - `allowed_tools = Some(list)` 时仅放行命中列表的工具（空列表表示全部禁止）；
/// - `allowed_tools = None` 时默认放行所有未被 `denied_tools` 禁止的工具；
/// - 名称匹配同时兼容规范名（如 `workspace_write_file` / `subagent`）与模型可见名
///   （如 `Write` / `Subagent`）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolSurfacePolicy {
    pub allowed_tools: Option<Vec<String>>,
    pub denied_tools: Vec<String>,
}

impl ToolSurfacePolicy {
    pub fn is_unrestricted(&self) -> bool {
        self.allowed_tools.is_none() && self.denied_tools.is_empty()
    }

    pub fn is_allowed(&self, tool_name: &str) -> bool {
        if self.is_unrestricted() {
            return true;
        }
        let target_canonical = canonical_or_raw_tool_name(tool_name);
        if self
            .denied_tools
            .iter()
            .any(|entry| tool_name_matches(entry, tool_name, &target_canonical))
        {
            return false;
        }
        match self.allowed_tools.as_deref() {
            None => true,
            Some(allowed) => allowed
                .iter()
                .any(|entry| tool_name_matches(entry, tool_name, &target_canonical)),
        }
    }
}

fn canonical_or_raw_tool_name(name: &str) -> String {
    let trimmed = name.trim();
    pony_protocol::tool_contract::names::canonical_tool_name(trimmed)
        .unwrap_or(trimmed)
        .to_string()
}

fn tool_name_matches(entry: &str, tool_name: &str, target_canonical: &str) -> bool {
    let entry_trimmed = entry.trim();
    if entry_trimmed.is_empty() {
        return false;
    }
    if entry_trimmed.eq_ignore_ascii_case(tool_name)
        || entry_trimmed.eq_ignore_ascii_case(target_canonical)
    {
        return true;
    }
    if let Some(entry_canonical) =
        pony_protocol::tool_contract::names::canonical_tool_name(entry_trimmed)
    {
        if entry_canonical == target_canonical || entry_canonical == tool_name {
            return true;
        }
    }
    if let Some(target_model) =
        pony_protocol::tool_contract::names::model_visible_tool_name_opt(target_canonical)
    {
        if entry_trimmed.eq_ignore_ascii_case(target_model) {
            return true;
        }
    }
    false
}
