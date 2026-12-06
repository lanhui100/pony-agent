#![expect(
    missing_debug_implementations,
    clippy::struct_excessive_bools,
    clippy::match_same_arms,
    clippy::wildcard_imports,
    reason = "DTOs relocated from control_plane/mod.rs during monolith split (B1795916673404)"
)]
use super::*;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostHealthSnapshot {
    pub app_name: String,
    pub app_version: String,
    pub runtime: String,
    pub graph_engine: String,
    pub graph_contract_version: String,
}

#[derive(Clone)]
pub struct RunTurnCommand {
    pub input: TurnInput,
}

#[derive(Clone)]
pub struct StartTurnStreamCommand {
    pub turn_id: String,
    pub input: TurnInput,
}

#[derive(Clone)]
pub struct StartGraphRunCommand {
    pub run_id: Option<String>,
    pub goal: String,
    pub input: TurnInput,
}

#[derive(Clone)]
pub struct StartGraphRunStreamCommand {
    pub turn_id: String,
    pub run_id: Option<String>,
    pub goal: String,
    pub input: TurnInput,
}

#[derive(Clone)]
pub struct ContinueGraphRunCommand {
    pub run_id: String,
    pub input: TurnInput,
}

#[derive(Clone)]
pub struct ContinueGraphRunStreamCommand {
    pub turn_id: String,
    pub run_id: String,
    pub input: TurnInput,
}

#[derive(Clone)]
pub struct ResumeGraphRunCommand {
    pub run_id: String,
    pub input: TurnInput,
}

#[derive(Clone)]
pub struct ResumeGraphRunStreamCommand {
    pub turn_id: String,
    pub run_id: String,
    pub input: TurnInput,
}

#[derive(Clone)]
pub struct StopTurnCommand {
    pub turn_id: String,
    /// wave-60 C1：结构化停止原因；`None` ⇒ 缺省 `user`（UI 显式停止）。
    pub stop_reason: Option<crate::agent::stop_escalation::StopReason>,
}

#[derive(Clone, Debug)]
pub struct SteerTurnCommand {
    pub turn_id: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SteerTurnResponse {
    pub turn_id: String,
    pub accepted: bool,
}

#[derive(Clone)]
pub struct StopGraphRunCommand {
    pub run_id: String,
}

/// watchdog 兜底命令（契约 watchdog-fix backend）：前端 watchdog 触发时携带 turn_id
/// 调用，后端立即幂等落盘 failed trace + checkpoint failed + request_stop。
#[derive(Clone)]
pub struct FailTurnForWatchdogCommand {
    pub turn_id: String,
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub error: String,
    pub reason: Option<String>,
}

#[derive(Clone, Default)]
pub struct ExecutionCheckpointQuery {
    pub turn_id: Option<String>,
    pub session_id: Option<String>,
}

#[derive(Clone, Default)]
pub struct SessionSnapshotQuery {
    pub session_id: Option<String>,
}

#[derive(Clone, Default)]
pub struct SessionRuntimeViewQuery {
    pub turn_id: Option<String>,
    pub session_id: Option<String>,
    pub node_id: Option<String>,
    pub run_id: Option<String>,
}

#[derive(Clone, Default)]
pub struct GraphRunSubmissionPlanQuery {
    pub session_id: Option<String>,
    pub node_id: Option<String>,
    pub run_id: Option<String>,
}

#[derive(Clone, Default)]
pub struct RetrievedContextQuery {
    pub turn_id: Option<String>,
    pub session_id: Option<String>,
    pub node_id: Option<String>,
    pub run_id: Option<String>,
}

#[derive(Clone, Default)]
pub struct ModelMonitorSummaryQuery {
    pub session_id: Option<String>,
}

#[derive(Clone, Default)]
pub struct CapabilityListQuery {
    pub source_id: Option<String>,
    pub kind: Option<String>,
}

#[derive(Clone, Default)]
pub struct SkillListQuery {
    pub source_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ApplyMcpSourceSnapshotCommand {
    pub snapshot: McpSourceSnapshot,
}

#[derive(Clone, Debug)]
pub struct ApplySkillSourceSnapshotCommand {
    pub snapshot: SkillSourceSnapshot,
}

#[derive(Clone)]
pub struct CapabilityInspectionQuery {
    pub capability_id: String,
}

#[derive(Clone)]
pub struct SkillInspectionQuery {
    pub skill_id: String,
}

#[derive(Clone)]
pub struct CapabilitySourceInspectionQuery {
    pub source_id: String,
}

#[derive(Clone)]
pub struct SkillSourceInspectionQuery {
    pub source_id: String,
}

#[derive(Clone)]
pub struct ModelMonitorSessionDrilldownQuery {
    pub session_id: String,
}

#[derive(Clone)]
pub struct DeleteSessionCommand {
    pub session_id: String,
}

#[derive(Clone, Default)]
pub struct GraphRunQuery {
    pub run_id: Option<String>,
}

#[derive(Clone, Default)]
pub struct GraphRunCheckpointQuery {
    pub run_id: Option<String>,
}

#[derive(Clone, Default)]
pub struct HostInspectionQuery {
    pub turn_id: Option<String>,
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub include_session: bool,
    pub include_retrieved: bool,
    pub include_sessions: bool,
    pub include_run: bool,
    pub include_runs: bool,
}

#[derive(Clone, Default)]
pub struct HistoryGraphQuery {
    pub session_id: Option<String>,
}

#[derive(Clone, Default)]
pub struct HistoryCursorQuery {
    pub session_id: Option<String>,
}

#[derive(Clone)]
pub struct CheckoutHistoryNodeCommand {
    pub session_id: Option<String>,
    pub node_id: String,
    pub mode: HistoryCheckoutMode,
    pub expected_cursor_version: Option<u64>,
}

#[derive(Clone)]
pub struct RestoreBranchHeadCommand {
    pub session_id: Option<String>,
    pub branch_id: Option<String>,
    pub expected_cursor_version: Option<u64>,
}

#[derive(Clone)]
pub struct ForkFromHistoryNodeCommand {
    pub session_id: Option<String>,
    pub node_id: String,
    pub expected_cursor_version: Option<u64>,
}

#[derive(Clone)]
pub struct SwitchHistoryBranchCommand {
    pub session_id: Option<String>,
    pub branch_id: String,
    pub expected_cursor_version: Option<u64>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostInspectionSnapshot {
    pub surface: String,
    pub turn: Option<ExecutionCheckpoint>,
    pub session: Option<SessionSnapshot>,
    pub retrieved: Option<RetrievedContextState>,
    pub sessions: Option<Vec<SessionOverview>>,
    pub run: Option<GraphRun>,
    pub runs: Option<Vec<GraphRun>>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRuntimeView {
    pub session: SessionSnapshot,
    pub message_state: MessageStateSnapshot,
    pub history_state_evidence: Option<Vec<HistoryStateHookEvidence>>,
    pub history_state_audit_summary: HistoryStateAuditSummary,
    pub run_control_audit_summary: RunControlAuditSummary,
    pub retrieved: RetrievedContextState,
    pub checkpoint: Option<ExecutionCheckpoint>,
    pub submission_plan: Option<GraphRunSubmissionPlan>,
    pub control_boundary_evidence: Option<Vec<GraphRunControlBoundaryEvidence>>,
    pub history_nodes: Option<Vec<HistoryNodeView>>,
    pub history_branches: Option<Vec<HistoryBranchView>>,
    pub history_cursor: Option<HistoryCursorState>,
    pub authority_mode: String,
    pub resolved_visible_node_id: Option<String>,
    pub active_branch_head_node_id: Option<String>,
    pub is_at_branch_head: bool,
    pub cursor_version: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageStateSnapshot {
    pub session_id: String,
    pub revision: String,
    pub messages: Vec<MessageStateEntry>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MessageStateEntry {
    pub message_id: String,
    pub turn_id: String,
    pub role: String,
    pub content: String,
    pub attachments: Vec<crate::agent::session::AttachmentReference>,
    pub status: Option<String>,
    pub reasoning_content: Option<String>,
    pub model_name: Option<String>,
    pub token_count: Option<u64>,
    pub tool_name: Option<String>,
    pub canonical_tool_name: Option<String>,
    pub display_name_zh: Option<String>,
    pub detail: Option<String>,
    pub duration_seconds: Option<f64>,
    pub error_detail: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageStateDelta {
    pub session_id: String,
    pub base_revision: String,
    pub target_revision: String,
    pub ops: Vec<MessageDeltaOp>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum MessageDeltaOp {
    TruncateAfter { message_id: Option<String> },
    Append { messages: Vec<MessageStateEntry> },
    ReplaceAll { messages: Vec<MessageStateEntry> },
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphRunSubmissionPlan {
    pub command: String,
    pub run_id: Option<String>,
    pub source: String,
    pub hook_point: String,
    pub canonical_event_type: String,
    pub canonical_phase: String,
    pub hook_envelope: Option<RunControlHookEnvelope>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelMonitorOverview {
    pub session_count: u64,
    pub request_count: u64,
    pub model_call_count: u64,
    pub tool_call_count: u64,
    pub hook_call_count: u64,
    pub blocked_hook_count: u64,
    pub failed_request_count: u64,
    pub retrieval_participation_count: u64,
    pub input_tokens: u64,
    pub cache_hit_input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub avg_first_token_latency_ms: Option<u64>,
    pub avg_turn_duration_ms: Option<u64>,
    pub avg_hook_duration_ms: Option<u64>,
    pub total_hook_duration_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelMonitorDimensionRow {
    pub key: String,
    pub label: String,
    pub request_count: u64,
    pub model_call_count: u64,
    pub failed_request_count: u64,
    pub retrieval_participation_count: u64,
    pub input_tokens: u64,
    pub cache_hit_input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub avg_first_token_latency_ms: Option<u64>,
    pub avg_turn_duration_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelMonitorToolRow {
    pub key: String,
    pub label: String,
    pub call_count: u64,
    pub failed_call_count: u64,
    pub avg_duration_ms: Option<u64>,
    pub total_duration_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelMonitorActivityRow {
    pub key: String,
    pub label: String,
    pub call_count: u64,
    pub failed_call_count: u64,
    pub avg_duration_ms: Option<u64>,
    pub total_duration_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelMonitorHookRow {
    pub key: String,
    pub label: String,
    pub call_count: u64,
    pub blocked_call_count: u64,
    pub avg_duration_ms: Option<u64>,
    pub total_duration_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelMonitorSessionRow {
    pub session_id: String,
    pub title: String,
    pub summary: String,
    pub updated_at_ms: u64,
    pub request_count: u64,
    pub model_call_count: u64,
    pub tool_call_count: u64,
    pub hook_call_count: u64,
    pub blocked_hook_count: u64,
    pub failed_request_count: u64,
    pub retrieval_participation_count: u64,
    pub input_tokens: u64,
    pub cache_hit_input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub avg_first_token_latency_ms: Option<u64>,
    pub avg_turn_duration_ms: Option<u64>,
    pub avg_hook_duration_ms: Option<u64>,
    pub total_hook_duration_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelMonitorSummaryView {
    pub overview: ModelMonitorOverview,
    pub providers: Vec<ModelMonitorDimensionRow>,
    pub models: Vec<ModelMonitorDimensionRow>,
    pub tools: Vec<ModelMonitorToolRow>,
    pub hook_classes: Vec<ModelMonitorHookRow>,
    pub hooks: Vec<ModelMonitorHookRow>,
    pub capability_sources: Vec<ModelMonitorActivityRow>,
    pub capability_invocation_modes: Vec<ModelMonitorActivityRow>,
    pub capability_failure_classes: Vec<ModelMonitorActivityRow>,
    pub skill_selections: Vec<ModelMonitorActivityRow>,
    pub skill_sources: Vec<ModelMonitorActivityRow>,
    pub skill_failure_layers: Vec<ModelMonitorActivityRow>,
    pub sessions: Vec<ModelMonitorSessionRow>,
    pub generated_at_ms: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelMonitorSessionDrilldownView {
    pub session_id: String,
    pub metrics: ModelMonitorSessionRow,
    pub runtime_view: SessionRuntimeView,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryCheckoutMode {
    TranscriptOnly,
    TranscriptAndWorkspace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryCursorMode {
    Live,
    Historical,
    HistoricalDirty,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryNodeView {
    pub node_id: String,
    pub session_id: String,
    pub parent_node_id: Option<String>,
    pub branch_id: String,
    pub forked_from_node_id: Option<String>,
    pub kind: String,
    pub turn_id: Option<String>,
    pub workspace_ref: WorkspaceRef,
    pub summary: Option<String>,
    pub title: Option<String>,
    pub turn_count: Option<usize>,
    pub created_at_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryBranchView {
    pub branch_id: String,
    pub session_id: String,
    pub base_node_id: Option<String>,
    pub head_node_id: Option<String>,
    pub forked_from_branch_id: Option<String>,
    pub forked_from_node_id: Option<String>,
    pub label: String,
    pub created_at_ms: Option<u64>,
    pub updated_at_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryCursorState {
    pub session_id: String,
    pub visible_node_id: Option<String>,
    pub active_branch_id: Option<String>,
    pub branch_head_node_id: Option<String>,
    pub workspace_node_id: Option<String>,
    pub mode: HistoryCursorMode,
    pub authority_mode: String,
    pub cursor_version: Option<u64>,
    pub is_at_branch_head: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryGraphView {
    pub session_id: String,
    pub nodes: Vec<HistoryNodeView>,
    pub branches: Vec<HistoryBranchView>,
    pub cursor: HistoryCursorState,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryCheckoutResponse {
    pub session_id: String,
    pub node_id: String,
    pub requested_mode: HistoryCheckoutMode,
    pub applied_mode: HistoryCheckoutMode,
    pub transcript_restore_applied: bool,
    pub workspace_rollback_capable: bool,
    pub workspace_rollback_applied: bool,
    pub degraded: bool,
    pub degradation_reason: Option<String>,
    pub history_state_evidence: Option<Vec<HistoryStateHookEvidence>>,
    pub history_state_audit_summary: HistoryStateAuditSummary,
    pub message_delta: MessageStateDelta,
    pub message_revision: String,
    pub cursor: HistoryCursorState,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreBranchHeadResponse {
    pub session_id: String,
    pub branch_id: Option<String>,
    pub restored_node_id: Option<String>,
    pub transcript_restore_applied: bool,
    pub workspace_rollback_capable: bool,
    pub workspace_rollback_applied: bool,
    pub degraded: bool,
    pub degradation_reason: Option<String>,
    pub history_state_evidence: Option<Vec<HistoryStateHookEvidence>>,
    pub history_state_audit_summary: HistoryStateAuditSummary,
    pub message_delta: MessageStateDelta,
    pub message_revision: String,
    pub cursor: HistoryCursorState,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkFromHistoryNodeResponse {
    pub session_id: String,
    pub node_id: String,
    pub branch: HistoryBranchView,
    pub history_state_evidence: Option<Vec<HistoryStateHookEvidence>>,
    pub history_state_audit_summary: HistoryStateAuditSummary,
    pub message_delta: MessageStateDelta,
    pub message_revision: String,
    pub cursor: HistoryCursorState,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchHistoryBranchResponse {
    pub session_id: String,
    pub branch_id: String,
    pub node_id: Option<String>,
    pub history_state_evidence: Option<Vec<HistoryStateHookEvidence>>,
    pub history_state_audit_summary: HistoryStateAuditSummary,
    pub message_delta: MessageStateDelta,
    pub message_revision: String,
    pub cursor: HistoryCursorState,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphRunTurnResponse {
    pub run: GraphRun,
    pub handoff: GraphTurnHandoff,
    pub decision: GraphDecision,
    pub event: GraphRunEvent,
    pub turn_result: TurnResult,
}

/// PA-171 C1：宿主流式轮的**终态归约**（供 goal 续轮循环判定「上一轮是否失败」）。
///
/// 与 `Result<(), String>` 的区别是语义层的：`Result::Err` 表示「该轮执行过但收口失败」，
/// 而一次上游 429 的轮次是「**执行成功 + `failed` 终态**」—— 只有本归约能区分两者。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnStreamOutcome {
    /// 该轮正常收口（含 graph 决策为 `Continue`、run 仍想续轮的情形）。
    Completed,
    /// 该轮以 `failed` 终态收口（上游超时/限流/工具失败等）。
    Failed { error: Option<String> },
    /// 该轮被取消（用户停止 / watchdog / graph 决策 `Cancel`）。
    Cancelled,
    /// 该轮挂在宿主控制请求上（Ask / 审批待作答）。
    Suspended,
    /// 旧无 run 事实的兜底路径（无法归约）；调用方必须按「不确定」处理，不得当作成功。
    Unknown,
}

/// PA-171 C1-A1：把终态 `(phase, error)` 与 graph 决策归约为 [`TurnStreamOutcome`]
/// （契约矩阵 §3.1 冻结表）。
///
/// 判定优先级：**决策真值优先**（`Fail ⇒ Failed` / `Cancel ⇒ Cancelled` /
/// `WaitUser ⇒ Suspended` / `Pause`（用户停止被折成 Pause）`⇒ Cancelled`），
/// 其余（`Continue`/`Complete`/无 run 事实）回落终态 phase 判定。
/// 未知 phase（含将来新增的相位）一律 `Unknown`：宁可让续轮停止，也不把不确定当成功。
///
/// PA-172 §7.2：提升为 `pub` 使归约真值表（决策五臂 × phase 五臂）可被集成测试逐行锚定；
/// 签名与语义**未变**（提升可见性不构成行为变更）。
pub fn turn_stream_outcome_from_terminal(
    phase: &str,
    error: Option<String>,
    decision: Option<GraphDecisionKind>,
) -> TurnStreamOutcome {
    if let Some(kind) = decision {
        match kind {
            GraphDecisionKind::Fail => return TurnStreamOutcome::Failed { error },
            GraphDecisionKind::Cancel => return TurnStreamOutcome::Cancelled,
            GraphDecisionKind::WaitUser => return TurnStreamOutcome::Suspended,
            GraphDecisionKind::Pause => return TurnStreamOutcome::Cancelled,
            GraphDecisionKind::Continue | GraphDecisionKind::Complete => {}
        }
    }
    match phase.trim().to_ascii_lowercase().as_str() {
        "completed" => TurnStreamOutcome::Completed,
        "failed" => TurnStreamOutcome::Failed { error },
        "cancelled" | "canceled" => TurnStreamOutcome::Cancelled,
        "suspended" => TurnStreamOutcome::Suspended,
        _ => TurnStreamOutcome::Unknown,
    }
}

/// O2（2026-11-27）：`GraphRunPhase` → `turn_stream_outcome_from_terminal` 认得的相位字符串。
///
/// 为什么不在 `graph.rs` 加 `as_str`：相位→字符串的线缆口径已经由 `serde` 的
/// `snake_case` 重命名固定，这里只做一次与之一致的映射，避免第二处真值源。
pub(crate) fn graph_run_phase_wire(phase: &crate::agent::graph::GraphRunPhase) -> &'static str {
    use crate::agent::graph::GraphRunPhase;
    match phase {
        GraphRunPhase::Ready => "ready",
        GraphRunPhase::Running => "running",
        GraphRunPhase::WaitingUser => "waiting_user",
        GraphRunPhase::Paused => "paused",
        GraphRunPhase::Completed => "completed",
        GraphRunPhase::Failed => "failed",
        GraphRunPhase::Cancelled => "cancelled",
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphRunControlResponse {
    pub run: GraphRun,
    pub event: GraphRunEvent,
    pub control_boundary_evidence: Option<GraphRunControlBoundaryEvidence>,
    pub run_control_audit_summary: RunControlAuditSummary,
    pub turn_stop: Option<StopTurnResponse>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphRunStreamStartResponse {
    pub run: GraphRun,
    pub event: GraphRunEvent,
    pub control_boundary_evidence: Option<GraphRunControlBoundaryEvidence>,
    pub run_control_audit_summary: RunControlAuditSummary,
    pub turn_id: String,
}

/// T7（安全 fail-open 修复）：goal 自动续轮/推进时，`TurnInput` 是授权事实的**唯一载体**
/// （F2 之后 dispatch 层不再有兜底槽位）。历史实现给续轮合成 `tool_authorization_mode: None`，
/// 于是 `GovernedPolicyEvaluator::evaluate_with_context` 里 `if let Some(auth_mode)` 直接跳过
/// read_only 拒绝 ⇒ **只读会话在续轮后可写可执行**。
///
/// 口径：继承原会话的授权事实；缺失或取值非法时取**最严**（`read_only`），绝不回落 Allow。
/// 注意 `plan_execution_approval` 不随续轮继承：审批证据绑定 `(session_id, plan_id)` 且有 TTL，
/// 必须由宿主针对具体计划步重新下发（C-141-4/5）。
pub(crate) fn continuation_tool_authorization_mode(inherited: Option<&str>) -> String {
    match inherited.map(str::trim) {
        Some("read_only") => "read_only".to_string(),
        Some("workspace_write") => "workspace_write".to_string(),
        Some("full_access") => "full_access".to_string(),
        _ => "read_only".to_string(),
    }
}

#[derive(Clone)]
pub struct PreparedGraphRunStream {
    pub run_id: String,
    pub turn_id: String,
    pub input: TurnInput,
    /// O4（2026-11-27）：本轮**结构化权威类别**，由发起方显式声明。
    ///
    /// `None` ⇒ 未声明，运行时回落文案嗅探（既有行为）；恢复轮入口
    /// （Ask/审批续跑）与 goal 续轮循环必须显式写入对应类别，否则恢复轮会被嗅探误判为
    /// 人类直发轮并拿到 ghost 类 goal 工具权威（审核报告 P1-1）。
    pub turn_kind: Option<crate::agent::dispatcher::TurnKind>,
}

/// O4：本 run 一轮的 `RunTurnFacts`（含发起方声明的结构化权威类别）。
///
/// 抽成函数而非内联：`execute_graph_run_stream_step` 与 `advance_graph_run_step` 两处
/// 逐字同构，且该函数已在代码规模棘轮上（`scripts/file-size-baseline.json`）——
/// 内联 5 行只为拼一个结构体不值得。
pub(crate) fn graph_run_turn_facts(
    run_id: &str,
    turn_id: &str,
    turn_kind: Option<crate::agent::dispatcher::TurnKind>,
) -> crate::agent::runtime::RunTurnFacts {
    crate::agent::runtime::RunTurnFacts {
        run_id: Some(run_id.to_string()),
        turn_id: Some(turn_id.to_string()),
        workspace_root: None,
        turn_kind,
    }
}
