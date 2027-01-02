// overflow_rescue: 上游返回 UpstreamContextOverflow / RequiresRequestMutation 时的受控溢出自救。
use super::compaction_ops::{
    compact_session_with_retain_override, concurrent_suffix, read_session_snapshot, CompactionMode,
    CompactionPrefixContext,
};
use super::{
    build_context_observation, provider_event_meta, runtime_log, AgentRuntime,
    BuildContextObservation, GraphAskResumeInjection, PlannedTurn, PreparedTurn,
    ProviderEventMeta, ProviderManager, ProviderRequest, SessionStore, TurnInput,
};
use crate::agent::compression::{
    apply_compression, compression_threshold_tokens, estimate_history_tokens,
    estimate_native_message_tokens, estimate_native_transcript_tokens, is_session_summary_message,
    trim_native_transcript_to_token_budget, wrap_summary_to_message, CompressionConfig,
};
use crate::agent::retry::{BackoffConfig, ProviderRetryPolicy};
use crate::agent::session::TurnHistoryMessage;
use crate::agent::tools::{ToolCall, ToolDefinition, ToolResult};
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};

const FALLBACK_TRIM_SUMMARY_XML: &str =
    "<session_summary>\nContext trimmed automatically after upstream context overflow.\n</session_summary>";

#[derive(Clone, Copy)]
pub(super) enum EmptyInputMode {
    AllowEmpty,
    RejectEmpty,
}

impl EmptyInputMode {
    fn reject_empty(self) -> bool {
        matches!(self, Self::RejectEmpty)
    }
}

/// 单轮 multi-hop ToolFollowup 的表面代数与压缩门控状态。
///
/// 用单调递增的 `SessionState::replace_generation` 替代裸布尔开关：
/// - `surface_generation`：当前 `planning_request` 所基于的 Model Surface 代数；
/// - `prestep_attempted_generation`：已执行过 hop-boundary `pre-step` 压缩检查的代数（防止 1-turn 会话每跳重复空转）；
/// - `rescued_from_generation`：已从哪个代数触发过溢出自救（同代不重复自救，代数推进后允许后续超长 hop 再次受控自救）。
#[derive(Clone, Debug, Default)]
pub(super) struct FollowupCompactionState {
    pub surface_generation: u64,
    pub prestep_attempted_generation: Option<u64>,
    pub rescued_from_generation: Option<u64>,
    pub capability_snapshot: Option<crate::agent::capabilities::TurnCapabilitySnapshot>,
    pub planner_skills: Vec<crate::agent::capability_bridge::SkillDescriptor>,
}

impl FollowupCompactionState {
    #[cfg(test)]
    pub(super) fn new(surface_generation: u64) -> Self {
        Self {
            surface_generation,
            prestep_attempted_generation: None,
            rescued_from_generation: None,
            capability_snapshot: None,
            planner_skills: Vec::new(),
        }
    }

    pub(super) fn with_snapshot(
        surface_generation: u64,
        capability_snapshot: crate::agent::capabilities::TurnCapabilitySnapshot,
        planner_skills: Vec<crate::agent::capability_bridge::SkillDescriptor>,
    ) -> Self {
        Self {
            surface_generation,
            prestep_attempted_generation: None,
            rescued_from_generation: None,
            capability_snapshot: Some(capability_snapshot),
            planner_skills,
        }
    }

    pub(super) fn can_attempt_prestep(&self) -> bool {
        self.prestep_attempted_generation != Some(self.surface_generation)
    }

    pub(super) fn can_rescue(&self) -> bool {
        self.rescued_from_generation != Some(self.surface_generation)
    }
}

/// 复用 `retry.rs` 单一码表判断错误是否属于可压缩自救的上下文/载荷溢出。
pub(super) fn is_context_overflow_error(error: &str) -> bool {
    ProviderRetryPolicy::new(BackoffConfig::default())
        .classify(error)
        .requires_request_mutation()
}

/// 从 followup 响应里提取溢出类错误（覆盖 `provider_failure_message` 与 OpenAI 1:1
/// `local_tool_followup_fallback_response` 的 `provider_mode == "fallback"`）。
pub(super) fn followup_overflow_error(
    response: &crate::agent::provider::ProviderResponse,
) -> Option<String> {
    if let Some(error) = super::provider_failure_message(
        &response.provider_mode,
        response.fallback_reason.as_deref(),
    ) {
        if is_context_overflow_error(&error) {
            return Some(error);
        }
        return None;
    }
    if response.provider_mode == "fallback" {
        if let Some(reason) = response.fallback_reason.as_deref() {
            if is_context_overflow_error(reason) {
                return Some(reason.to_string());
            }
        }
    }
    None
}

fn estimate_pending_hop_tokens(calls: &[ToolCall], results: &[ToolResult]) -> usize {
    let mut total_chars = 0usize;
    for call in calls {
        total_chars = total_chars
            .saturating_add(call.name.len())
            .saturating_add(call.arguments.to_string().len());
    }
    for result in results {
        total_chars = total_chars
            .saturating_add(result.output.len())
            .saturating_add(result.tool_name.len());
    }
    total_chars / 4
}

/// Steer 中断回滚 `accumulated_messages`：
/// - 若本轮流式 followup 未发生代际切换（`current_gen == pre_gen`），直接恢复 `pre_acc`；
/// - 若流式 followup 内曾发生溢出自救推进了 `surface_generation`，则基于最新的 `planning_request`
///   与 `prior_batches` 重建一致的 `accumulated_messages`，避免把旧代 `pre_acc` 写回新代状态。
pub(super) fn restore_accumulated_after_steer(
    provider: &ProviderManager,
    planning_request: &ProviderRequest,
    prior_batches: &[(Option<Value>, Vec<ToolCall>, Vec<ToolResult>)],
    accumulated_messages: &mut Vec<Value>,
    pre_acc: Vec<Value>,
    pre_gen: u64,
    current_gen: u64,
) {
    if current_gen == pre_gen {
        *accumulated_messages = pre_acc;
        return;
    }
    if prior_batches.is_empty() {
        accumulated_messages.clear();
        return;
    }
    match provider.rebuild_followup_messages_for_batches(planning_request, prior_batches) {
        Ok(mut rebuilt) => {
            super::tool_recovery::maybe_soft_trim_accumulated_followup_messages(
                provider,
                &mut rebuilt,
            );
            *accumulated_messages = rebuilt;
        }
        Err(_) => {
            accumulated_messages.clear();
        }
    }
}

/// 换绑侧是否已经按新模型窗口裁剪过本跳请求面（W-C × #302 压缩的接口）。
///
/// 用枚举而不是 `bool`：本函数已有多个 bool 参数，再加一个裸 bool 会触发
/// `clippy::fn_params_excessive_bools`，而调用点上的 `true`/`false` 也读不出语义。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum RebindTrim {
    /// 换绑没发生、或窗口没收缩 ⇒ 压缩按 #302 既有规则运行。
    Untrimmed,
    /// 换绑已把本跳请求面裁进新预算 ⇒ 跳过本次压缩（理由见函数文档）。
    AlreadyTrimmed,
}

impl AgentRuntime {
    /// 延迟系统提示词与 followup 状态重建：仅在会话 `replace_generation` 推进后调用，
    /// 跳过冗余 `auto_compact_before_turn`，固定当前 turn 的 `provider`，并在所有可失败步骤
    /// 成功后原子提交 `planning_request` / `provider_meta` / `context_observation` / `accumulated_messages`。
    #[expect(clippy::too_many_arguments, reason = "deferred rebuild updates planning request, meta, observation, and accumulated messages together")]
    fn rebuild_followup_state_after_compaction(
        &self,
        input: &TurnInput,
        empty_mode: EmptyInputMode,
        ask_injection: Option<&GraphAskResumeInjection>,
        prior_batches: &[(Option<Value>, Vec<ToolCall>, Vec<ToolResult>)],
        provider: &ProviderManager,
        planning_request: &mut ProviderRequest,
        provider_meta: &mut ProviderEventMeta,
        context_observation: &mut BuildContextObservation,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
    ) -> Result<u64, String> {
        let rebuilt = self.rebuild_prepared_turn_after_compaction(
            input,
            empty_mode.reject_empty(),
            ask_injection,
            Some(provider),
        )?;
        let new_generation = rebuilt.surface_replace_generation;
        let next_observation = build_context_observation(&rebuilt.planning_request, tools);
        let next_meta = provider_event_meta(&rebuilt.provider);
        let next_accumulated = if prior_batches.is_empty() {
            Vec::new()
        } else {
            let mut acc = rebuilt
                .provider
                .rebuild_followup_messages_for_batches(&rebuilt.planning_request, prior_batches)?;
            super::tool_recovery::maybe_soft_trim_accumulated_followup_messages(
                &rebuilt.provider,
                &mut acc,
            );
            acc
        };
        *planning_request = rebuilt.planning_request;
        *provider_meta = next_meta;
        *context_observation = next_observation;
        *accumulated_messages = next_accumulated;
        Ok(new_generation)
    }

    /// Hop-boundary `pre-step` 压缩检查（对齐 DSH pre-step 边界）：
    /// 1. 先执行零 LLM 内存软剪枝（若已落回阈值以下，保留原 KV 前缀直接返回）；
    /// 2. 仍超阈值（且 `threshold > 0`）且当前 `surface_generation` 尚未检查过时：
    ///    - 若并发压缩已推进 `replace_generation`，直接延迟重建 `planning_request` 与 `accumulated_messages`；
    ///    - 否则若存在可压缩的历史轮次，主动触发一次会话压缩并延迟重建系统提示词与 followup 消息；
    /// 3. 失败/不可压缩一律 best-effort 降级放行，不阻塞当前 hop。
    ///
    /// `rebind_trim` 为 [`RebindTrim::AlreadyTrimmed`] ⇒ **跳过**本次压缩。为什么必须跳过：
    /// - 本条压缩读的是**会话快照全量历史**（`snapshot.history` / `provider_native_transcript`），
    ///   看不到换绑按新模型窗口裁好的请求面；
    /// - 而它又在换绑之后运行，于是会拿超限历史去请求压缩，被新模型的小窗口 400 拒掉
    ///   （实测 `context_length_exceeded: 42196 > 32768`）；
    /// - 请求安全性已由换绑的裁剪保证，跳过只损失「省 token」这点收益；
    ///   下一跳窗口不再收缩时压缩照常运行。
    #[expect(clippy::too_many_arguments, reason = "hop-boundary pre-step compaction updates request, meta, observation, accumulated messages, and generation state")]
    pub(super) fn prepare_hop_boundary_compaction(
        &self,
        rebind_trim: RebindTrim,
        input: &TurnInput,
        empty_mode: EmptyInputMode,
        ask_injection: Option<&GraphAskResumeInjection>,
        prior_batches: &[(Option<Value>, Vec<ToolCall>, Vec<ToolResult>)],
        provider: &ProviderManager,
        planning_request: &mut ProviderRequest,
        provider_meta: &mut ProviderEventMeta,
        context_observation: &mut BuildContextObservation,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        pending_calls: &[ToolCall],
        pending_results: &[ToolResult],
        compaction_state: &mut FollowupCompactionState,
    ) -> bool {
        if rebind_trim == RebindTrim::AlreadyTrimmed {
            runtime_log("turn:hop-prestep-skipped-shrunk-window reason=rebind-already-trimmed".to_string());
            return false;
        }
        super::tool_recovery::maybe_soft_trim_accumulated_followup_messages(
            provider,
            accumulated_messages,
        );
        let config = CompressionConfig::from_env();
        let Some(threshold) = compression_threshold_tokens(provider, &config) else {
            return false;
        };
        if threshold == 0 {
            return false;
        }
        let base_tokens = if !accumulated_messages.is_empty() {
            estimate_native_transcript_tokens(accumulated_messages)
        } else if !planning_request.native_messages.is_empty() {
            estimate_native_transcript_tokens(&planning_request.native_messages)
        } else {
            planning_request.input.iter().map(|m| m.content.len() / 4 + 4).sum()
        };
        let hop_tokens =
            base_tokens.saturating_add(estimate_pending_hop_tokens(pending_calls, pending_results));
        if hop_tokens <= threshold || !compaction_state.can_attempt_prestep() {
            return false;
        }
        let Some(session_id) = input
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return false;
        };

        let base_generation = compaction_state.surface_generation;
        compaction_state.prestep_attempted_generation = Some(base_generation);
        let snapshot = read_session_snapshot(&self.sessions, session_id);

        if snapshot.replace_generation > base_generation {
            match self.rebuild_followup_state_after_compaction(
                input,
                empty_mode,
                ask_injection,
                prior_batches,
                provider,
                planning_request,
                provider_meta,
                context_observation,
                tools,
                accumulated_messages,
            ) {
                Ok(new_gen) => {
                    compaction_state.surface_generation = new_gen;
                    runtime_log(format!(
                        "turn:hop-prestep-synced-generation session={session_id} gen={base_generation}->{new_gen} hop_tokens={hop_tokens} threshold={threshold}"
                    ));
                    return true;
                }
                Err(err) => {
                    runtime_log(format!(
                        "turn:hop-prestep-rebuild-failed session={session_id} err={err}"
                    ));
                    return false;
                }
            }
        }

        if snapshot.history.len() <= 2 && snapshot.provider_native_transcript.len() <= 2 {
            return false;
        }
        let harness_mode = crate::agent::minimal_mode::resolve_turn_harness_mode(
            Some(session_id),
            input.harness_mode,
        );
        let prefix_ctx = match compaction_state.capability_snapshot.as_ref() {
            Some(snap) => self.compaction_prefix_context_with_snapshot(
                snap,
                &compaction_state.planner_skills,
                harness_mode,
                input.workspace_mode.as_deref(),
            ),
            None => self.compaction_prefix_context(
                provider,
                harness_mode,
                input.workspace_mode.as_deref(),
            ),
        };
        match compact_session_with_retain_override(
            &self.sessions,
            provider.clone(),
            session_id,
            CompactionMode::Forced,
            None,
            &prefix_ctx,
        ) {
            Ok(outcome) if outcome.compacted => match self.rebuild_followup_state_after_compaction(
                input,
                empty_mode,
                ask_injection,
                prior_batches,
                provider,
                planning_request,
                provider_meta,
                context_observation,
                tools,
                accumulated_messages,
            ) {
                Ok(new_gen) => {
                    compaction_state.surface_generation = new_gen;
                    runtime_log(format!(
                        "turn:hop-prestep-compacted session={session_id} gen={base_generation}->{new_gen} hop_tokens={hop_tokens} threshold={threshold} compressed={} kept={}",
                        outcome.compressed_count, outcome.kept_count
                    ));
                    true
                }
                Err(err) => {
                    runtime_log(format!(
                        "turn:hop-prestep-rebuild-failed session={session_id} err={err}"
                    ));
                    false
                }
            },
            Ok(outcome) => {
                runtime_log(format!(
                    "turn:hop-prestep-skipped session={session_id} reason={} hop_tokens={hop_tokens} threshold={threshold}",
                    outcome.reason
                ));
                false
            }
            Err(err) => {
                runtime_log(format!(
                    "turn:hop-prestep-failed session={session_id} err={err}"
                ));
                false
            }
        }
    }

    /// 捕获溢出错误后执行一次受 `replace_generation` 门控的会话瘦身并延迟重建 `PreparedTurn`；未收缩则返回原错误。
    #[expect(clippy::too_many_arguments, reason = "overflow rescue coordinates turn input, prepared state, and mutable provider metadata")]
    pub(super) fn rescue_prepared_after_overflow(
        &self,
        input: &TurnInput,
        turn_id: &str,
        empty_mode: EmptyInputMode,
        ask_injection: Option<&GraphAskResumeInjection>,
        prepared: &mut PreparedTurn,
        provider_meta: &mut ProviderEventMeta,
        error: String,
    ) -> Result<(), String> {
        let previous_tail = prepared.post_user_native_tail.clone();
        let prefix_ctx = self.compaction_prefix_context_with_snapshot(
            &prepared.capability_snapshot,
            &prepared.planner_skills,
            prepared.harness_mode,
            input.workspace_mode.as_deref(),
        );
        match rescue_session_after_context_overflow_for_generation(
            &self.sessions,
            &prepared.provider,
            input.session_id.as_deref(),
            &prefix_ctx,
            prepared.surface_replace_generation,
        ) {
            Ok(true) => {
                *prepared = self.rebuild_prepared_turn_after_compaction(
                    input,
                    empty_mode.reject_empty(),
                    ask_injection,
                    Some(&prepared.provider),
                )?;
                *provider_meta = provider_event_meta(&prepared.provider);
                super::turn_events::emit_added_runtime_reminders(
                    input.session_id.as_deref(),
                    turn_id,
                    &previous_tail,
                    &prepared.post_user_native_tail,
                );
                Ok(())
            }
            _ => Err(error),
        }
    }

    /// 同步 `plan_turn` 包装：首跳遇 `RequiresRequestMutation` 时自救一次并重规划。
    pub(super) fn plan_turn_with_overflow_rescue(
        &self,
        input: &TurnInput,
        turn_id: &str,
        empty_mode: EmptyInputMode,
        ask_injection: Option<&GraphAskResumeInjection>,
        prepared: &mut PreparedTurn,
        provider_meta: &mut ProviderEventMeta,
    ) -> Result<PlannedTurn, String> {
        match self.plan_turn(prepared) {
            Err(error) if is_context_overflow_error(&error) => {
                self.rescue_prepared_after_overflow(
                    input,
                    turn_id,
                    empty_mode,
                    ask_injection,
                    prepared,
                    provider_meta,
                    error,
                )?;
                self.plan_turn(prepared)
            }
            other => other,
        }
    }

    /// ToolFollowup 阶段的受控溢出自救：按 `replace_generation` 门控紧缩会话历史、
    /// 延迟重建系统提示词与 `planning_request`，并基于本轮前置已闭合批次重建干净 `accumulated_messages`。
    #[expect(clippy::too_many_arguments, reason = "followup rescue updates planning request, meta, observation, accumulated messages, and generation state")]
    pub(super) fn rescue_followup_after_overflow(
        &self,
        input: &TurnInput,
        empty_mode: EmptyInputMode,
        ask_injection: Option<&GraphAskResumeInjection>,
        prior_batches: &[(Option<Value>, Vec<ToolCall>, Vec<ToolResult>)],
        provider: &ProviderManager,
        planning_request: &mut ProviderRequest,
        provider_meta: &mut ProviderEventMeta,
        context_observation: &mut BuildContextObservation,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        compaction_state: &mut FollowupCompactionState,
        error: String,
    ) -> Result<(), String> {
        if !compaction_state.can_rescue() {
            return Err(error);
        }
        let base_generation = compaction_state.surface_generation;
        let harness_mode = crate::agent::minimal_mode::resolve_turn_harness_mode(
            input.session_id.as_deref(),
            input.harness_mode,
        );
        let prefix_ctx = match compaction_state.capability_snapshot.as_ref() {
            Some(snap) => self.compaction_prefix_context_with_snapshot(
                snap,
                &compaction_state.planner_skills,
                harness_mode,
                input.workspace_mode.as_deref(),
            ),
            None => self.compaction_prefix_context(
                provider,
                harness_mode,
                input.workspace_mode.as_deref(),
            ),
        };
        match rescue_session_after_context_overflow_for_generation(
            &self.sessions,
            provider,
            input.session_id.as_deref(),
            &prefix_ctx,
            base_generation,
        ) {
            Ok(true) => {
                let new_gen = self.rebuild_followup_state_after_compaction(
                    input,
                    empty_mode,
                    ask_injection,
                    prior_batches,
                    provider,
                    planning_request,
                    provider_meta,
                    context_observation,
                    tools,
                    accumulated_messages,
                )?;
                compaction_state.rescued_from_generation = Some(base_generation);
                compaction_state.surface_generation = new_gen;
                Ok(())
            }
            _ => Err(error),
        }
    }

    #[expect(clippy::too_many_arguments, reason = "sync followup loop wraps hop-boundary pre-step compaction, provider dispatch, and single overflow rescue")]
    pub(super) fn run_sync_tool_followup_with_rescue(
        &self,
        input: &TurnInput,
        ask_injection: Option<&GraphAskResumeInjection>,
        prior_batches: &[(Option<Value>, Vec<ToolCall>, Vec<ToolResult>)],
        provider: &ProviderManager,
        planning_request: &mut ProviderRequest,
        active_provider_meta: &mut ProviderEventMeta,
        context_observation: &mut BuildContextObservation,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        current_assistant_message: Option<&Value>,
        executed_calls: &[ToolCall],
        executed_results: &[ToolResult],
        compaction_state: &mut FollowupCompactionState,
    ) -> Result<
        (
            crate::agent::provider::ProviderResponse,
            crate::agent::retry::PureCallWindow,
        ),
        (String, bool),
    > {
        let mut hop_rescued = false;
        loop {
            if !hop_rescued {
                self.prepare_hop_boundary_compaction(
                    RebindTrim::Untrimmed,
                    input,
                    EmptyInputMode::AllowEmpty,
                    ask_injection,
                    prior_batches,
                    provider,
                    planning_request,
                    active_provider_meta,
                    context_observation,
                    tools,
                    accumulated_messages,
                    executed_calls,
                    executed_results,
                    compaction_state,
                );
            }
            let started_at = crate::agent::retry::begin_provider_attempt_window();
            let followup_result = if executed_calls.len() == 1 {
                super::provider_followup_with_mode(
                    provider,
                    planning_request,
                    tools,
                    accumulated_messages,
                    current_assistant_message,
                    &executed_calls[0],
                    &executed_results[0],
                    crate::agent::turn_flow::LlmRequestMode::ToolFollowup,
                )
            } else {
                super::provider_followup_with_calls(
                    provider,
                    planning_request,
                    tools,
                    accumulated_messages,
                    current_assistant_message,
                    executed_calls,
                    executed_results,
                    crate::agent::turn_flow::LlmRequestMode::ToolFollowup,
                )
            };
            let window = crate::agent::retry::take_pure_call_window(started_at, None);
            match followup_result {
                Ok(response) => {
                    if let Some(error) = followup_overflow_error(&response) {
                        if !hop_rescued
                            && self
                                .rescue_followup_after_overflow(
                                    input,
                                    EmptyInputMode::AllowEmpty,
                                    ask_injection,
                                    prior_batches,
                                    provider,
                                    planning_request,
                                    active_provider_meta,
                                    context_observation,
                                    tools,
                                    accumulated_messages,
                                    compaction_state,
                                    error.clone(),
                                )
                                .is_ok()
                        {
                            hop_rescued = true;
                            continue;
                        }
                        if hop_rescued || compaction_state.rescued_from_generation.is_some() {
                            return Err((error, true));
                        }
                    }
                    return Ok((response, window));
                }
                Err(error) => {
                    if !hop_rescued
                        && is_context_overflow_error(&error)
                        && self
                            .rescue_followup_after_overflow(
                                input,
                                EmptyInputMode::AllowEmpty,
                                ask_injection,
                                prior_batches,
                                provider,
                                planning_request,
                                active_provider_meta,
                                context_observation,
                                tools,
                                accumulated_messages,
                                compaction_state,
                                error.clone(),
                            )
                            .is_ok()
                    {
                        hop_rescued = true;
                        continue;
                    }
                    return Err((error, false));
                }
            }
        }
    }

    #[expect(clippy::too_many_arguments, reason = "stream followup loop wraps streaming dispatch and single overflow rescue")]
    pub(super) fn run_stream_tool_followup_with_rescue<F>(
        &self,
        control: &super::ExecutionControlRegistry,
        turn_id: &str,
        input: &TurnInput,
        ask_injection: Option<&GraphAskResumeInjection>,
        prior_batches: &[(Option<Value>, Vec<ToolCall>, Vec<ToolResult>)],
        provider: &ProviderManager,
        planning_request: &mut ProviderRequest,
        active_provider_meta: &mut ProviderEventMeta,
        context_observation: &mut BuildContextObservation,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        compaction_state: &mut FollowupCompactionState,
        mut run_once: F,
    ) -> Result<crate::agent::provider::ProviderResponse, (String, bool)>
    where
        F: FnMut(
            &ProviderRequest,
            &mut Vec<Value>,
        ) -> (Result<crate::agent::provider::ProviderResponse, String>, bool),
    {
        let mut hop_rescued = false;
        loop {
            let (followup_result, emitted_visible) = run_once(planning_request, accumulated_messages);
            match followup_result {
                Ok(response) => {
                    if let Some(error) = followup_overflow_error(&response) {
                        if !hop_rescued
                            && !self.should_cancel_turn(control, turn_id)
                            && !emitted_visible
                            && self
                                .rescue_followup_after_overflow(
                                    input,
                                    EmptyInputMode::RejectEmpty,
                                    ask_injection,
                                    prior_batches,
                                    provider,
                                    planning_request,
                                    active_provider_meta,
                                    context_observation,
                                    tools,
                                    accumulated_messages,
                                    compaction_state,
                                    error.clone(),
                                )
                                .is_ok()
                        {
                            hop_rescued = true;
                            continue;
                        }
                        if hop_rescued || compaction_state.rescued_from_generation.is_some() {
                            return Err((error, true));
                        }
                    }
                    return Ok(response);
                }
                Err(error) => {
                    if !hop_rescued
                        && !self.should_cancel_turn(control, turn_id)
                        && !emitted_visible
                        && is_context_overflow_error(&error)
                        && self
                            .rescue_followup_after_overflow(
                                input,
                                EmptyInputMode::RejectEmpty,
                                ask_injection,
                                prior_batches,
                                provider,
                                planning_request,
                                active_provider_meta,
                                context_observation,
                                tools,
                                accumulated_messages,
                                compaction_state,
                                error.clone(),
                            )
                            .is_ok()
                    {
                        hop_rescued = true;
                        continue;
                    }
                    return Err((error, false));
                }
            }
        }
    }
}

fn commit_fallback_trim(
    sessions: &Arc<RwLock<SessionStore>>,
    session_id: &str,
    base_history: &[TurnHistoryMessage],
    base_transcript: &[Value],
    mut target_history: Vec<TurnHistoryMessage>,
    mut target_transcript: Vec<Value>,
    summary_for_log: String,
) -> Result<(), String> {
    let mut store = sessions.write().unwrap_or_else(|e| {
        tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
        e.into_inner()
    });
    let current = store.snapshot_at_readonly(Some(session_id), None, &[]);
    let appended_history = concurrent_suffix(base_history, &current.history, "history")?;
    let appended_transcript = concurrent_suffix(
        base_transcript,
        &current.provider_native_transcript,
        "transcript",
    )?;
    target_history.extend(appended_history);
    target_transcript.extend(appended_transcript);
    store.commit_compaction(
        Some(session_id),
        target_history,
        target_transcript,
        summary_for_log,
    );
    Ok(())
}

/// 捕获 `RequiresRequestMutation` 后的单次受控瘦身入口（`Ok(true)` 表示会话已实质收缩）。
#[cfg(test)]
pub(super) fn rescue_session_after_context_overflow(
    sessions: &Arc<RwLock<SessionStore>>,
    provider: &ProviderManager,
    session_id: Option<&str>,
    prefix_ctx: &CompactionPrefixContext,
) -> Result<bool, String> {
    let base_generation = session_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|sid| read_session_snapshot(sessions, sid).replace_generation)
        .unwrap_or(0);
    rescue_session_after_context_overflow_for_generation(
        sessions,
        provider,
        session_id,
        prefix_ctx,
        base_generation,
    )
}

/// 受 `replace_generation` 门控的溢出自救入口：
/// - 若 `session.replace_generation > base_replace_generation`，说明并发/先前压缩已替换 Model Surface，
///   直接返回 `Ok(true)` 由调用方重建请求，避免重复压缩；
/// - 否则执行标准摘要压缩或协议安全裁剪，并验证 `replace_generation` 确实单调推进后返回 `Ok(true)`。
pub(super) fn rescue_session_after_context_overflow_for_generation(
    sessions: &Arc<RwLock<SessionStore>>,
    provider: &ProviderManager,
    session_id: Option<&str>,
    prefix_ctx: &CompactionPrefixContext,
    base_replace_generation: u64,
) -> Result<bool, String> {
    let Some(session_id) = session_id.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(false);
    };
    let initial = read_session_snapshot(sessions, session_id);
    if initial.replace_generation > base_replace_generation {
        runtime_log(format!(
            "overflow_rescue:session={session_id} mode=reuse_newer_generation gen={base_replace_generation}->{}",
            initial.replace_generation
        ));
        return Ok(true);
    }
    let before_transcript_tokens =
        estimate_native_transcript_tokens(&initial.provider_native_transcript);

    // 1) 优先尝试标准摘要压缩（保留预算收紧为 0 = 只保最后一轮，压掉所有更早轮次）。
    let mut step1_advanced = false;
    if let Ok(outcome) = compact_session_with_retain_override(
        sessions,
        provider.clone(),
        session_id,
        CompactionMode::Forced,
        Some(0),
        prefix_ctx,
    ) {
        if outcome.compacted {
            let after = read_session_snapshot(sessions, session_id);
            let after_transcript_tokens =
                estimate_native_transcript_tokens(&after.provider_native_transcript);
            let gen_advanced = after.replace_generation > base_replace_generation;
            if gen_advanced
                && (before_transcript_tokens == 0
                    || after_transcript_tokens < (before_transcript_tokens * 8 / 10).max(1))
            {
                runtime_log(format!(
                    "overflow_rescue:session={session_id} mode=compact_retain_zero \
                     compressed={} gen={base_replace_generation}->{} transcript_tokens={before_transcript_tokens}->{after_transcript_tokens}",
                    outcome.compressed_count, after.replace_generation
                ));
                return Ok(true);
            }
            if gen_advanced
                && (before_transcript_tokens == 0
                    || after_transcript_tokens < before_transcript_tokens)
            {
                step1_advanced = true;
            }
        }
    }

    // 2) 单轮超长（`history_too_short`）或摘要调用自身失败：按协议闭合边界缩减原生转录 / 历史。
    let base = read_session_snapshot(sessions, session_id);
    if !base.provider_native_transcript.is_empty() {
        let before_tokens = estimate_native_transcript_tokens(&base.provider_native_transcript);
        let target_tokens = (before_tokens / 2).max(2_048);
        let fallback_summary_message = wrap_summary_to_message(FALLBACK_TRIM_SUMMARY_XML);
        let fallback_summary_for_log = fallback_summary_message.content.clone();
        let fallback_summary_native = json!({
            "role": "user",
            "content": fallback_summary_for_log,
        });
        let had_multi_user_turns = base
            .provider_native_transcript
            .iter()
            .filter(|msg| pony_protocol::tool_pruner::is_real_native_user_message(msg))
            .count()
            > 1;

        let mut trimmed =
            trim_native_transcript_to_token_budget(&base.provider_native_transcript, target_tokens);
        if had_multi_user_turns
            && !trimmed.first().is_some_and(is_session_summary_message)
        {
            let summary_tokens = estimate_native_message_tokens(&fallback_summary_native);
            let tail_budget = target_tokens.saturating_sub(summary_tokens).max(512);
            let tail =
                trim_native_transcript_to_token_budget(&base.provider_native_transcript, tail_budget);
            let mut with_summary = Vec::with_capacity(tail.len() + 1);
            with_summary.push(fallback_summary_native);
            with_summary.extend(tail);
            if estimate_native_transcript_tokens(&with_summary) < before_tokens {
                trimmed = with_summary;
            }
        }
        let target_history = if had_multi_user_turns {
            let compressed = apply_compression(base.history.clone(), fallback_summary_message, 0);
            if compressed.compressed_count > 0 {
                compressed.history
            } else {
                base.history.clone()
            }
        } else {
            base.history.clone()
        };

        let after_tokens = estimate_native_transcript_tokens(&trimmed);
        if trimmed.len() < base.provider_native_transcript.len() || after_tokens < before_tokens {
            commit_fallback_trim(
                sessions,
                session_id,
                &base.history,
                &base.provider_native_transcript,
                target_history,
                trimmed,
                fallback_summary_for_log,
            )?;
            runtime_log(format!(
                "overflow_rescue:session={session_id} mode=transcript_trim \
                 transcript_tokens={before_tokens}->{after_tokens}"
            ));
            return Ok(true);
        }
    }

    if base.history.len() > 2 {
        let summary_message = wrap_summary_to_message(FALLBACK_TRIM_SUMMARY_XML);
        let summary_for_log = summary_message.content.clone();
        let before_tokens = estimate_history_tokens(&base.history);
        let compressed = apply_compression(base.history.clone(), summary_message, 0);
        if compressed.compressed_count > 0 {
            let after_tokens = estimate_history_tokens(&compressed.history);
            commit_fallback_trim(
                sessions,
                session_id,
                &base.history,
                &base.provider_native_transcript,
                compressed.history,
                Vec::new(),
                summary_for_log,
            )?;
            runtime_log(format!(
                "overflow_rescue:session={session_id} mode=history_trim \
                 history_tokens={before_tokens}->{after_tokens}"
            ));
            return Ok(true);
        }
    }

    if step1_advanced || base.replace_generation > base_replace_generation {
        runtime_log(format!(
            "overflow_rescue:session={session_id} mode=step1_or_concurrent_gen_advanced gen={base_replace_generation}->{}",
            base.replace_generation
        ));
        return Ok(true);
    }

    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::AgentRuntimeBuilder;
    use crate::agent::config::{
        ProviderModelCapabilities, ProviderSelectionResolver, ResolvedProviderSelection,
        ThinkingParamPattern,
    };
    use crate::agent::provider::{ProviderAuthType, ProviderProtocol};
    use crate::agent::runtime_helper::TestRuntimeGuard;
    use crate::agent::session::TurnHistoryMessage;
    use crate::agent::tools::{ToolCall, ToolExecutor, ToolResult};
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex, RwLock};
    use std::thread;

    struct DummyResolver(ResolvedProviderSelection);
    impl ProviderSelectionResolver for DummyResolver {
        fn resolve_provider_selection(
            &self,
            _provider_id: Option<&str>,
            _model_id: Option<&str>,
        ) -> ResolvedProviderSelection {
            self.0.clone()
        }
    }

    struct NoopExecutor;
    impl ToolExecutor for NoopExecutor {
        fn execute(&self, _call: &ToolCall) -> ToolResult {
            ToolResult {
                tool_name: "noop".to_string(),
                status: "ok".to_string(),
                output: String::new(),
                duration_ms: 0,
                images: Vec::new(),
            }
        }
    }

    fn make_selection(base_url: String) -> ResolvedProviderSelection {
        ResolvedProviderSelection {
            requested_name: "overflow-test".to_string(),
            provider_name: "overflow-test".to_string(),
            protocol: ProviderProtocol::OpenAiCompletions,
            base_url,
            auth_type: ProviderAuthType::Auto,
            api_key_env_var: "OVERFLOW_TEST_API_KEY".to_string(),
            api_key: Some("test-key".to_string()),
            model: "deepseek-free".to_string(),
            temperature: 0.2,
            max_output_tokens: 1024,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            capabilities: ProviderModelCapabilities {
                context_window_tokens: Some(1_000_000),
                supports_tools: true,
                supports_streaming: false,
                supports_image_input: false,
                supports_reasoning: false,
                ..Default::default()
            },
            thinking_param_pattern: ThinkingParamPattern::EffortStandard,
        }
    }

    fn read_http_request_body(stream: &mut std::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut header_end = None;
        let mut content_length = 0usize;
        loop {
            let n = stream.read(&mut chunk).expect("read http chunk");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if header_end.is_none() {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&buf[..pos]);
                    for line in headers.lines() {
                        if let Some((name, val)) = line.split_once(':') {
                            if name.eq_ignore_ascii_case("content-length") {
                                content_length = val.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                }
            }
            if let Some(end) = header_end {
                if buf.len() >= end + content_length {
                    return String::from_utf8_lossy(&buf[end..end + content_length]).to_string();
                }
            }
        }
        String::new()
    }

    #[test]
    fn rescue_trims_single_giant_turn_native_transcript() {
        let _guard = TestRuntimeGuard::new();
        let sessions = Arc::new(RwLock::new(SessionStore::memory_only()));
        let sid = "rescue-single-turn";
        let mut transcript = vec![json!({ "role": "user", "content": "start giant task" })];
        for i in 0..12 {
            transcript.push(json!({
                "role": "assistant",
                "content": "",
                "reasoning_content": "r".repeat(600),
                "tool_calls": [{
                    "id": format!("call_{i}"),
                    "type": "function",
                    "function": { "name": "Run", "arguments": "{}" }
                }]
            }));
            transcript.push(json!({
                "role": "tool",
                "tool_call_id": format!("call_{i}"),
                "content": "o".repeat(2_000)
            }));
        }
        {
            let mut store = sessions.write().unwrap_or_else(|e| e.into_inner());
            store.commit_compaction(
                Some(sid),
                vec![TurnHistoryMessage {
                    role: "user".to_string(),
                    content: "start giant task".to_string(),
                    ..Default::default()
                }],
                transcript.clone(),
                String::new(),
            );
        }

        let before_tokens = estimate_native_transcript_tokens(&transcript);
        let provider = ProviderManager::new(make_selection("http://127.0.0.1:1/v1".to_string()));
        let prefix_ctx = CompactionPrefixContext::minimal_fallback(pony_protocol::harness_mode::HarnessMode::Standard);
        let rescued = rescue_session_after_context_overflow(&sessions, &provider, Some(sid), &prefix_ctx)
            .expect("single-turn fallback trim must succeed without network");
        assert!(rescued, "must shrink oversized single-turn transcript");

        let after = read_session_snapshot(&sessions, sid);
        let after_tokens = estimate_native_transcript_tokens(&after.provider_native_transcript);
        assert!(after_tokens < before_tokens, "{after_tokens} < {before_tokens}");
        assert_eq!(
            after.provider_native_transcript.first().and_then(|v| v.get("role")).and_then(|v| v.as_str()),
            Some("user")
        );
    }

    #[test]
    fn run_turn_rescues_400_context_overflow_and_retries_with_smaller_payload() {
        let _guard = TestRuntimeGuard::new();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let seen_bodies: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_bodies_srv = Arc::clone(&seen_bodies);

        let handle = thread::spawn(move || {
            // 1) Initial turn call -> 400 context_length_exceeded
            // 2) Compaction summary call -> 200 summary
            // 3) Retried turn call -> 200 final answer
            for step in 0..3 {
                let (mut stream, _) = listener.accept().expect("accept request");
                let body = read_http_request_body(&mut stream);
                seen_bodies_srv
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(body.len());

                let (status, resp_json) = if step == 0 {
                    (
                        "400 Bad Request",
                        json!({
                            "error": {
                                "message": "This model's maximum context length is 128000 tokens.",
                                "code": "context_length_exceeded"
                            }
                        })
                        .to_string(),
                    )
                } else if body.contains("context compression task") {
                    (
                        "200 OK",
                        json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": "<session_summary>\ngoal: recover overflow\n</session_summary>"
                                }
                            }]
                        })
                        .to_string(),
                    )
                } else {
                    (
                        "200 OK",
                        json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": "溢出自救成功"
                                }
                            }]
                        })
                        .to_string(),
                    )
                };

                let http = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_json}",
                    resp_json.len()
                );
                stream.write_all(http.as_bytes()).expect("write response");
            }
        });

        let base_url = format!("http://{addr}/v1");
        let runtime = AgentRuntimeBuilder::new()
            .session_store(SessionStore::memory_only())
            .provider_resolver(Box::new(DummyResolver(make_selection(base_url))))
            .tool_executor(Box::new(NoopExecutor))
            .build();
        let sessions = runtime.sessions_handle();
        let sid = "overflow-e2e-session";
        {
            let mut history = Vec::new();
            let mut transcript = Vec::new();
            for i in 0..4 {
                history.push(TurnHistoryMessage {
                    role: "user".to_string(),
                    content: format!("turn {i}"),
                    ..Default::default()
                });
                history.push(TurnHistoryMessage {
                    role: "assistant".to_string(),
                    content: format!("reply {i}"),
                    ..Default::default()
                });
                transcript.push(json!({ "role": "user", "content": format!("turn {i}") }));
                transcript.push(json!({
                    "role": "assistant",
                    "content": "",
                    "reasoning_content": "z".repeat(4_000),
                    "tool_calls": [{
                        "id": format!("call_{i}"),
                        "type": "function",
                        "function": { "name": "Run", "arguments": "{}" }
                    }]
                }));
                transcript.push(json!({
                    "role": "tool",
                    "tool_call_id": format!("call_{i}"),
                    "content": "d".repeat(6_000)
                }));
                transcript.push(json!({
                    "role": "assistant",
                    "content": format!("reply {i}"),
                    "reasoning_content": format!("final {i}")
                }));
            }
            let mut store = sessions.write().unwrap_or_else(|e| e.into_inner());
            store.commit_compaction(Some(sid), history, transcript, String::new());
        }

        let result = runtime.run_turn(TurnInput {
            session_id: Some(sid.to_string()),
            message: "继续".to_string(),
            display_message: None,
            images: Vec::new(),
            workspace_mode: None,
            tool_authorization_mode: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            node_id: None,
            history: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        });
        handle.join().expect("mock server finished");

        assert_eq!(result.assistant_message, "溢出自救成功");
        let bodies = seen_bodies.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(bodies.len(), 3, "must issue overflowed + summary + retried request");
        assert!(
            bodies[2] < bodies[0],
            "retried payload ({}) must be strictly smaller than initial overflowed payload ({})",
            bodies[2],
            bodies[0]
        );
        let rescued_snapshot = read_session_snapshot(&sessions, sid);
        assert!(
            rescued_snapshot
                .provider_native_transcript
                .iter()
                .any(is_session_summary_message),
            "compacted/rescued native transcript must retain <session_summary> so native_tool_flow does not lose earlier context"
        );
    }

    fn seed_overflow_session_history(
        sessions: &Arc<RwLock<SessionStore>>,
        sid: &str,
    ) {
        let mut history = Vec::new();
        let mut transcript = Vec::new();
        for i in 0..4 {
            history.push(TurnHistoryMessage {
                role: "user".to_string(),
                content: format!("turn {i}"),
                ..Default::default()
            });
            history.push(TurnHistoryMessage {
                role: "assistant".to_string(),
                content: format!("reply {i}"),
                ..Default::default()
            });
            transcript.push(json!({ "role": "user", "content": format!("turn {i}") }));
            transcript.push(json!({
                "role": "assistant",
                "content": "",
                "reasoning_content": "z".repeat(4_000),
                "tool_calls": [{
                    "id": format!("call_{i}"),
                    "type": "function",
                    "function": { "name": "Run", "arguments": "{}" }
                }]
            }));
            transcript.push(json!({
                "role": "tool",
                "tool_call_id": format!("call_{i}"),
                "content": "d".repeat(6_000)
            }));
            transcript.push(json!({
                "role": "assistant",
                "content": format!("reply {i}"),
                "reasoning_content": format!("final {i}")
            }));
        }
        let mut store = sessions.write().unwrap_or_else(|e| e.into_inner());
        store.commit_compaction(Some(sid), history, transcript, String::new());
    }

    fn test_turn_input(sid: &str, message: &str) -> TurnInput {
        TurnInput {
            session_id: Some(sid.to_string()),
            message: message.to_string(),
            display_message: None,
            images: Vec::new(),
            workspace_mode: None,
            tool_authorization_mode: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            node_id: None,
            history: Vec::new(),
            workspace_id: None,
            harness_mode: None,
        }
    }

    fn tool_call_choice_response() -> String {
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "reasoning_content": "need tool",
                    "tool_calls": [{
                        "id": "call_followup_1",
                        "type": "function",
                        "function": {
                            "name": "workspace_list_files",
                            "arguments": "{\"path\":\".\"}"
                        }
                    }]
                }
            }]
        })
        .to_string()
    }

    struct SinkRecorder(Mutex<Vec<(String, super::super::TurnStreamEvent)>>);
    impl super::super::TurnEventSink for SinkRecorder {
        fn emit(&self, name: &str, payload: super::super::TurnStreamEvent) {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((name.to_string(), payload));
        }
    }

    #[test]
    fn sync_tool_followup_rescues_413_overflow_once_and_retries_once() {
        let _guard = TestRuntimeGuard::new();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let seen_bodies: Arc<Mutex<Vec<(usize, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen_bodies);

        let handle = thread::spawn(move || {
            for step in 0..4 {
                let (mut stream, _) = listener.accept().expect("accept request");
                let body = read_http_request_body(&mut stream);
                let is_summary = body.contains("context compression task");
                seen_srv
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((body.len(), is_summary));

                let (status, resp_json) = if step == 0 {
                    ("200 OK", tool_call_choice_response())
                } else if step == 1 {
                    (
                        "413 Payload Too Large",
                        json!({ "error": { "message": "413 Payload Too Large" } }).to_string(),
                    )
                } else if is_summary {
                    (
                        "200 OK",
                        json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": "<session_summary>\ngoal: recover followup\n</session_summary>"
                                }
                            }]
                        })
                        .to_string(),
                    )
                } else {
                    (
                        "200 OK",
                        json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": "followup 自救成功"
                                }
                            }]
                        })
                        .to_string(),
                    )
                };

                let http = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_json}",
                    resp_json.len()
                );
                stream.write_all(http.as_bytes()).expect("write response");
            }
        });

        let base_url = format!("http://{addr}/v1");
        let runtime = AgentRuntimeBuilder::new()
            .session_store(SessionStore::memory_only())
            .provider_resolver(Box::new(DummyResolver(make_selection(base_url))))
            .tool_executor(Box::new(NoopExecutor))
            .build();
        let sessions = runtime.sessions_handle();
        let sid = "followup-rescue-sync-413";
        seed_overflow_session_history(&sessions, sid);

        let result = runtime.run_turn(test_turn_input(sid, "请检查目录并汇报"));
        handle.join().expect("mock server finished");

        assert_eq!(result.assistant_message, "followup 自救成功");
        let bodies = seen_bodies.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            bodies.len(),
            4,
            "expected initial + overflowed followup + 1 rescue summary + 1 retried followup"
        );
        assert!(bodies[2].1, "step 2 must be rescue compaction summary");
        assert!(!bodies[3].1, "step 3 must be retried followup");
        assert!(
            bodies[3].0 < bodies[1].0,
            "retried followup payload ({}) must be strictly smaller than overflowed followup ({})",
            bodies[3].0,
            bodies[1].0
        );
    }

    #[test]
    fn sync_tool_followup_400_overflow_rescues_once_and_fails_on_second_overflow() {
        let _guard = TestRuntimeGuard::new();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let summary_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let summary_calls_srv = Arc::clone(&summary_calls);
        let total_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let total_calls_srv = Arc::clone(&total_calls);

        let handle = thread::spawn(move || {
            for step in 0..4 {
                let (mut stream, _) = listener.accept().expect("accept request");
                let body = read_http_request_body(&mut stream);
                total_calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let is_summary = body.contains("context compression task");
                if is_summary {
                    summary_calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }

                let (status, resp_json) = if step == 0 {
                    ("200 OK", tool_call_choice_response())
                } else if is_summary {
                    (
                        "200 OK",
                        json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": "<session_summary>\ngoal: compact once\n</session_summary>"
                                }
                            }]
                        })
                        .to_string(),
                    )
                } else {
                    (
                        "400 Bad Request",
                        json!({
                            "error": {
                                "message": "This model's maximum context length is 128000 tokens.",
                                "code": "context_length_exceeded"
                            }
                        })
                        .to_string(),
                    )
                };

                let http = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_json}",
                    resp_json.len()
                );
                stream.write_all(http.as_bytes()).expect("write response");
            }
        });

        let base_url = format!("http://{addr}/v1");
        let runtime = AgentRuntimeBuilder::new()
            .session_store(SessionStore::memory_only())
            .provider_resolver(Box::new(DummyResolver(make_selection(base_url))))
            .tool_executor(Box::new(NoopExecutor))
            .build();
        let sessions = runtime.sessions_handle();
        let sid = "followup-rescue-sync-twice";
        seed_overflow_session_history(&sessions, sid);

        let result = runtime.run_turn(test_turn_input(sid, "继续检查"));
        handle.join().expect("mock server finished");

        assert_eq!(result.phase, "failed");
        assert_eq!(
            summary_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "rescue must run at most once"
        );
        assert_eq!(
            total_calls.load(std::sync::atomic::Ordering::SeqCst),
            4,
            "must stop after 1 rescue + 1 followup retry without looping"
        );
    }

    #[test]
    fn sync_tool_followup_non_overflow_400_does_not_trigger_rescue() {
        let _guard = TestRuntimeGuard::new();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let total_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let total_calls_srv = Arc::clone(&total_calls);

        let handle = thread::spawn(move || {
            for step in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept request");
                let _body = read_http_request_body(&mut stream);
                total_calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

                let (status, resp_json) = if step == 0 {
                    ("200 OK", tool_call_choice_response())
                } else {
                    (
                        "400 Bad Request",
                        json!({
                            "error": {
                                "message": "invalid max_tokens: must be >= 1",
                                "code": "invalid_request_error"
                            }
                        })
                        .to_string(),
                    )
                };

                let http = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_json}",
                    resp_json.len()
                );
                stream.write_all(http.as_bytes()).expect("write response");
            }
        });

        let base_url = format!("http://{addr}/v1");
        let runtime = AgentRuntimeBuilder::new()
            .session_store(SessionStore::memory_only())
            .provider_resolver(Box::new(DummyResolver(make_selection(base_url))))
            .tool_executor(Box::new(NoopExecutor))
            .build();
        let sessions = runtime.sessions_handle();
        let sid = "followup-non-overflow-400";
        seed_overflow_session_history(&sessions, sid);

        let result = runtime.run_turn(test_turn_input(sid, "检查目录"));
        handle.join().expect("mock server finished");

        assert_eq!(result.provider_mode, "fallback");
        assert!(
            result
                .fallback_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("invalid max_tokens")),
            "expected non-overflow 400 fallback reason, got {:?}",
            result.fallback_reason
        );
        assert_eq!(
            total_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "non-overflow 400 must not trigger summary rescue or followup retry"
        );
    }

    fn make_streaming_selection(base_url: String) -> ResolvedProviderSelection {
        let mut selection = make_selection(base_url);
        selection.capabilities.supports_streaming = true;
        selection
    }

    fn sse_tool_call_response() -> String {
        let chunk = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "reasoning_content": "need tool",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_followup_1",
                        "type": "function",
                        "function": {
                            "name": "workspace_list_files",
                            "arguments": "{\"path\":\".\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        format!("data: {chunk}\n\ndata: [DONE]\n\n")
    }

    fn sse_text_response(text: &str) -> String {
        let chunk = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "content": text
                },
                "finish_reason": "stop"
            }]
        });
        format!("data: {chunk}\n\ndata: [DONE]\n\n")
    }

    #[test]
    fn stream_tool_followup_non_overflow_400_fails_without_rescue() {
        let _guard = TestRuntimeGuard::new();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let total_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let total_calls_srv = Arc::clone(&total_calls);

        let handle = thread::spawn(move || {
            for step in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept request");
                let _body = read_http_request_body(&mut stream);
                total_calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

                let (status, content_type, body) = if step == 0 {
                    ("200 OK", "text/event-stream", sse_tool_call_response())
                } else {
                    (
                        "400 Bad Request",
                        "application/json",
                        json!({
                            "error": {
                                "message": "invalid max_tokens: must be >= 1",
                                "code": "invalid_request_error"
                            }
                        })
                        .to_string(),
                    )
                };

                let http = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(http.as_bytes()).expect("write response");
            }
        });

        let base_url = format!("http://{addr}/v1");
        let runtime = AgentRuntimeBuilder::new()
            .session_store(SessionStore::memory_only())
            .provider_resolver(Box::new(DummyResolver(make_streaming_selection(base_url))))
            .tool_executor(Box::new(NoopExecutor))
            .build();
        let sessions = runtime.sessions_handle();
        let sid = "followup-stream-non-overflow-400";
        seed_overflow_session_history(&sessions, sid);

        let control = super::super::ExecutionControlRegistry::new();
        let turn_id = "turn-stream-non-overflow-400".to_string();
        control.register_turn(&turn_id, Some(sid), None);
        let sink = SinkRecorder(Mutex::new(Vec::new()));
        runtime.start_turn_stream_with_control(
            &sink,
            &control,
            turn_id,
            test_turn_input(sid, "检查目录"),
        );
        handle.join().expect("mock server finished");

        let events = sink.0.lock().unwrap_or_else(|e| e.into_inner());
        assert!(events.iter().any(|(name, _)| name == "turn:failed"));
        assert_eq!(total_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn stream_tool_followup_rescues_413_once_and_completes() {
        let _guard = TestRuntimeGuard::new();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let seen_bodies: Arc<Mutex<Vec<(usize, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen_bodies);

        let handle = thread::spawn(move || {
            for step in 0..4 {
                let (mut stream, _) = listener.accept().expect("accept request");
                let body = read_http_request_body(&mut stream);
                let is_summary = body.contains("context compression task");
                seen_srv
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((body.len(), is_summary));

                let (status, content_type, resp) = if step == 0 {
                    ("200 OK", "text/event-stream", sse_tool_call_response())
                } else if step == 1 {
                    (
                        "413 Payload Too Large",
                        "application/json",
                        json!({ "error": { "message": "413 Payload Too Large" } }).to_string(),
                    )
                } else if is_summary {
                    (
                        "200 OK",
                        "application/json",
                        json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": "<session_summary>\ngoal: recover stream followup\n</session_summary>"
                                }
                            }]
                        })
                        .to_string(),
                    )
                } else {
                    (
                        "200 OK",
                        "text/event-stream",
                        sse_text_response("流式 followup 自救成功"),
                    )
                };

                let http = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                    resp.len()
                );
                stream.write_all(http.as_bytes()).expect("write response");
            }
        });

        let base_url = format!("http://{addr}/v1");
        let runtime = AgentRuntimeBuilder::new()
            .session_store(SessionStore::memory_only())
            .provider_resolver(Box::new(DummyResolver(make_streaming_selection(base_url))))
            .tool_executor(Box::new(NoopExecutor))
            .build();
        let sessions = runtime.sessions_handle();
        let sid = "followup-rescue-stream-413";
        seed_overflow_session_history(&sessions, sid);

        let control = super::super::ExecutionControlRegistry::new();
        let turn_id = "turn-stream-followup-rescue".to_string();
        control.register_turn(&turn_id, Some(sid), None);
        let sink = SinkRecorder(Mutex::new(Vec::new()));
        runtime.start_turn_stream_with_control(
            &sink,
            &control,
            turn_id,
            test_turn_input(sid, "请流式检查并汇报"),
        );
        handle.join().expect("mock server finished");

        let events = sink.0.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            events.iter().any(|(name, payload)| {
                name == "turn:completed"
                    && payload.text.as_deref() == Some("流式 followup 自救成功")
            }),
            "expected turn:completed with rescued text, got {:?}",
            events.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>()
        );
        let bodies = seen_bodies.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(bodies.len(), 4);
        assert!(bodies[2].1);
        assert!(bodies[3].0 < bodies[1].0);
    }

    #[test]
    fn stream_tool_followup_does_not_rescue_when_turn_is_cancelled() {
        let _guard = TestRuntimeGuard::new();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let control = Arc::new(super::super::ExecutionControlRegistry::new());
        let turn_id = "turn-stream-followup-cancel".to_string();
        let sid = "followup-rescue-stream-cancel";
        control.register_turn(&turn_id, Some(sid), None);

        let total_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let total_calls_srv = Arc::clone(&total_calls);
        let control_srv = Arc::clone(&control);
        let turn_id_srv = turn_id.clone();

        let handle = thread::spawn(move || {
            for step in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept request");
                let _body = read_http_request_body(&mut stream);
                total_calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

                let (status, content_type, resp_json) = if step == 0 {
                    ("200 OK", "text/event-stream", sse_tool_call_response())
                } else {
                    let _ = control_srv.request_stop(
                        &turn_id_srv,
                        crate::agent::stop_escalation::StopReason::User,
                    );
                    (
                        "413 Payload Too Large",
                        "application/json",
                        json!({ "error": { "message": "413 Payload Too Large" } }).to_string(),
                    )
                };

                let http = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_json}",
                    resp_json.len()
                );
                stream.write_all(http.as_bytes()).expect("write response");
            }
        });

        let base_url = format!("http://{addr}/v1");
        let runtime = AgentRuntimeBuilder::new()
            .session_store(SessionStore::memory_only())
            .provider_resolver(Box::new(DummyResolver(make_streaming_selection(base_url))))
            .tool_executor(Box::new(NoopExecutor))
            .build();
        let sessions = runtime.sessions_handle();
        seed_overflow_session_history(&sessions, sid);

        let sink = SinkRecorder(Mutex::new(Vec::new()));
        runtime.start_turn_stream_with_control(
            &sink,
            &control,
            turn_id,
            test_turn_input(sid, "先执行工具再取消"),
        );
        handle.join().expect("mock server finished");

        assert_eq!(
            total_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "cancelled turn must not trigger rescue summary or followup retry"
        );
    }

    #[test]
    fn followup_compaction_state_gates_prestep_and_rescue_by_generation() {
        let mut state = FollowupCompactionState::new(3);
        assert!(state.can_attempt_prestep());
        assert!(state.can_rescue());

        state.prestep_attempted_generation = Some(3);
        assert!(!state.can_attempt_prestep(), "same generation must not re-attempt prestep");
        assert!(state.can_rescue(), "rescue remains available on generation 3");

        state.rescued_from_generation = Some(3);
        assert!(!state.can_rescue(), "same generation must not double-rescue");

        // Advancing surface_generation unlocks both gates for subsequent hops.
        state.surface_generation = 4;
        assert!(state.can_attempt_prestep());
        assert!(state.can_rescue());
    }

    #[test]
    fn rescue_session_fast_paths_when_replace_generation_already_advanced() {
        let sessions = Arc::new(RwLock::new(SessionStore::memory_only()));
        let sid = "rescue-reuse-newer-gen";
        seed_overflow_session_history(&sessions, sid);
        // Commit a compaction so replace_generation advances from 0 -> 1.
        {
            let mut store = sessions.write().unwrap();
            let snap = store.snapshot_at_readonly(Some(sid), None, &[]);
            store.commit_compaction(
                Some(sid),
                snap.history,
                snap.provider_native_transcript,
                "<session_summary>concurrent summary</session_summary>".to_string(),
            );
        }
        let gen_after = read_session_snapshot(&sessions, sid).replace_generation;
        assert!(gen_after >= 1);

        // Provider points to an unreachable endpoint: if fast-path didn't trigger, LLM call would fail/block.
        let selection = make_streaming_selection("http://127.0.0.1:9/v1".to_string());
        let provider = ProviderManager::new(selection);
        let prefix_ctx = CompactionPrefixContext::minimal_fallback(
            pony_protocol::harness_mode::HarnessMode::Standard,
        );
        let rescued = rescue_session_after_context_overflow_for_generation(
            &sessions,
            &provider,
            Some(sid),
            &prefix_ctx,
            0,
        )
        .expect("must fast-path without network call");
        assert!(rescued);
        assert_eq!(
            read_session_snapshot(&sessions, sid).replace_generation,
            gen_after,
            "fast-path must not double-compact or bump replace_generation again"
        );
    }

    #[test]
    fn hop_boundary_prestep_compaction_syncs_concurrent_generation_without_llm_call() {
        let mut selection = make_streaming_selection("http://127.0.0.1:9/v1".to_string());
        selection.capabilities.context_window_tokens = Some(32_000);
        selection.max_output_tokens = 2048;

        let runtime = AgentRuntimeBuilder::new()
            .session_store(SessionStore::memory_only())
            .provider_resolver(Box::new(DummyResolver(selection)))
            .tool_executor(Box::new(NoopExecutor))
            .build();
        let sessions = runtime.sessions_handle();
        let sid = "hop-prestep-sync-gen";
        seed_overflow_session_history(&sessions, sid);

        let input = test_turn_input(sid, "continue");
        let mut prepared = runtime
            .rebuild_prepared_turn_after_compaction(&input, true, None, None)
            .expect("initial prepare");
        let initial_gen = prepared.surface_replace_generation;

        // Simulate a concurrent compaction advancing replace_generation while this hop was in flight.
        {
            let mut store = sessions.write().unwrap();
            store.commit_compaction(
                Some(sid),
                vec![wrap_summary_to_message("<session_summary>compacted concurrently</session_summary>")],
                vec![json!({
                    "role": "user",
                    "content": "<session_summary>compacted concurrently</session_summary>"
                })],
                "<session_summary>compacted concurrently</session_summary>".to_string(),
            );
            assert!(store.snapshot_at_readonly(Some(sid), None, &[]).replace_generation > initial_gen);
        }

        let mut provider_meta = provider_event_meta(&prepared.provider);
        let mut context_obs = prepared.build_context_observation.clone();
        // Push accumulated_messages above the 16k window threshold (protected tail keeps it > threshold after soft trim).
        let mut accumulated = vec![
            json!({ "role": "user", "content": "u".repeat(60_000) }),
        ];
        let mut state = FollowupCompactionState::new(initial_gen);

        let compacted = runtime.prepare_hop_boundary_compaction(
            RebindTrim::Untrimmed,
            &input,
            EmptyInputMode::RejectEmpty,
            None,
            &[],
            &prepared.provider,
            &mut prepared.planning_request,
            &mut provider_meta,
            &mut context_obs,
            &prepared.tools,
            &mut accumulated,
            &[],
            &[],
            &mut state,
        );
        assert!(compacted, "should sync to newer concurrent replace_generation");
        assert!(state.surface_generation > initial_gen);
        let in_native = prepared.planning_request.native_messages.iter().any(|m| {
            m.get("content")
                .and_then(Value::as_str)
                .is_some_and(|c| c.contains("compacted concurrently"))
        });
        let in_input = prepared
            .planning_request
            .input
            .iter()
            .any(|m| m.content.contains("compacted concurrently"));
        assert!(
            in_native || in_input,
            "deferred rebuild must refresh planning_request with compacted surface"
        );
    }

    #[test]
    fn hop_boundary_prestep_compaction_triggers_proactively_and_rebuilds_system_prompt() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let addr = listener.local_addr().expect("local_addr");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_server = Arc::clone(&calls);

        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut raw = Vec::new();
                let mut chunk = [0u8; 8192];
                let mut header_end = None;
                let mut content_len: usize = 0;
                while let Ok(n) = stream.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if header_end.is_none() {
                        let sep = raw.windows(4).position(|w| w == b"\r\n\r\n");
                        if let Some(pos) = sep {
                            header_end = Some(pos + 4);
                            let headers = String::from_utf8_lossy(&raw[..pos]);
                            for line in headers.lines() {
                                if let Some(val) = line
                                    .strip_prefix("Content-Length:")
                                    .or_else(|| line.strip_prefix("content-length:"))
                                {
                                    content_len = val.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                    if header_end.is_some_and(|end| raw.len() >= end + content_len) {
                        break;
                    }
                }
                calls_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let sse = concat!(
                    r#"data: {"choices":[{"delta":{"content":"<session_summary>hop prestep summary</session_summary>"},"finish_reason":"stop"}]}"#, "\n\n",
                    "data: [DONE]\n\n",
                );
                let http = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                stream.write_all(http.as_bytes()).expect("write sse");
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
        });

        let mut selection = make_streaming_selection(format!("http://{addr}/v1"));
        selection.capabilities.context_window_tokens = Some(32_000);
        selection.max_output_tokens = 2048;

        let runtime = AgentRuntimeBuilder::new()
            .session_store(SessionStore::memory_only())
            .provider_resolver(Box::new(DummyResolver(selection)))
            .tool_executor(Box::new(NoopExecutor))
            .build();
        let sessions = runtime.sessions_handle();
        let sid = "hop-prestep-proactive";
        seed_overflow_session_history(&sessions, sid);

        let input = test_turn_input(sid, "next hop");
        let mut prepared = runtime
            .rebuild_prepared_turn_after_compaction(&input, true, None, None)
            .expect("prepare");
        let initial_gen = prepared.surface_replace_generation;
        let mut provider_meta = provider_event_meta(&prepared.provider);
        let mut context_obs = prepared.build_context_observation.clone();
        // Oversized non-tool user message in accumulated_messages pushes hop > 16k threshold even after soft-trim.
        let mut accumulated = vec![
            json!({ "role": "user", "content": "x".repeat(60_000) }),
        ];
        let mut state = FollowupCompactionState::new(initial_gen);

        let compacted = runtime.prepare_hop_boundary_compaction(
            RebindTrim::Untrimmed,
            &input,
            EmptyInputMode::RejectEmpty,
            None,
            &[],
            &prepared.provider,
            &mut prepared.planning_request,
            &mut provider_meta,
            &mut context_obs,
            &prepared.tools,
            &mut accumulated,
            &[],
            &[],
            &mut state,
        );
        handle.join().expect("mock server join");

        assert!(compacted, "hop-boundary prestep should proactively compact");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(state.surface_generation > initial_gen);
        assert!(
            prepared.planning_request.native_messages.iter().any(|m| {
                m.get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|c| c.contains("hop prestep summary"))
            }),
            "rebuilt planning_request must contain the newly compacted summary"
        );
    }

    #[test]
    fn hop_boundary_prestep_skips_llm_when_soft_trim_brings_hop_below_threshold() {
        let mut selection = make_streaming_selection("http://127.0.0.1:9/v1".to_string());
        selection.capabilities.context_window_tokens = Some(32_000);
        selection.max_output_tokens = 2048;

        let runtime = AgentRuntimeBuilder::new()
            .session_store(SessionStore::memory_only())
            .provider_resolver(Box::new(DummyResolver(selection)))
            .tool_executor(Box::new(NoopExecutor))
            .build();
        let sessions = runtime.sessions_handle();
        let sid = "hop-prestep-soft-trim-only";
        seed_overflow_session_history(&sessions, sid);

        let input = test_turn_input(sid, "next hop");
        let mut prepared = runtime
            .rebuild_prepared_turn_after_compaction(&input, true, None, None)
            .expect("prepare");
        let initial_gen = prepared.surface_replace_generation;
        let mut provider_meta = provider_event_meta(&prepared.provider);
        let mut context_obs = prepared.build_context_observation.clone();
        let mut accumulated = vec![
            json!({ "role": "user", "content": "start" }),
            json!({ "role": "tool", "tool_call_id": "t1", "content": "z".repeat(80_000) }),
            json!({ "role": "assistant", "content": "mid" }),
            json!({ "role": "tool", "tool_call_id": "t2", "content": "small" }),
            json!({ "role": "assistant", "content": "done" }),
        ];
        let mut state = FollowupCompactionState::new(initial_gen);

        let compacted = runtime.prepare_hop_boundary_compaction(
            RebindTrim::Untrimmed,
            &input,
            EmptyInputMode::RejectEmpty,
            None,
            &[],
            &prepared.provider,
            &mut prepared.planning_request,
            &mut provider_meta,
            &mut context_obs,
            &prepared.tools,
            &mut accumulated,
            &[],
            &[],
            &mut state,
        );
        assert!(!compacted, "soft trim alone brought hop below threshold; must skip LLM compaction");
        assert_eq!(state.surface_generation, initial_gen);
        assert!(accumulated[1]["content"]
            .as_str()
            .unwrap()
            .contains(crate::agent::tool_pruner::PRUNE_MARKER));
    }

    #[test]
    fn hop_boundary_prestep_skips_when_threshold_is_zero() {
        // 16k window with 2048 max_output_tokens and 16384 headroom saturates threshold to 0;
        // pre-step compaction must not fire unsolicitedly on tiny windows.
        let mut selection = make_streaming_selection("http://127.0.0.1:9/v1".to_string());
        selection.capabilities.context_window_tokens = Some(16_000);
        selection.max_output_tokens = 2048;

        let runtime = AgentRuntimeBuilder::new()
            .session_store(SessionStore::memory_only())
            .provider_resolver(Box::new(DummyResolver(selection)))
            .tool_executor(Box::new(NoopExecutor))
            .build();
        let sessions = runtime.sessions_handle();
        let sid = "hop-prestep-zero-threshold";
        seed_overflow_session_history(&sessions, sid);

        let input = test_turn_input(sid, "tiny");
        let mut prepared = runtime
            .rebuild_prepared_turn_after_compaction(&input, true, None, None)
            .expect("prepare");
        let initial_gen = prepared.surface_replace_generation;
        let mut provider_meta = provider_event_meta(&prepared.provider);
        let mut context_obs = prepared.build_context_observation.clone();
        let mut accumulated = vec![json!({ "role": "user", "content": "small message" })];
        let mut state = FollowupCompactionState::new(initial_gen);

        let compacted = runtime.prepare_hop_boundary_compaction(
            RebindTrim::Untrimmed,
            &input,
            EmptyInputMode::RejectEmpty,
            None,
            &[],
            &prepared.provider,
            &mut prepared.planning_request,
            &mut provider_meta,
            &mut context_obs,
            &prepared.tools,
            &mut accumulated,
            &[],
            &[],
            &mut state,
        );
        assert!(!compacted, "threshold == 0 must skip pre-step compaction");
        assert_eq!(state.surface_generation, initial_gen);
        assert_eq!(state.prestep_attempted_generation, None);
    }

    #[test]
    fn hop_boundary_prestep_counts_pending_tool_results_on_hop_one() {
        let mut selection = make_streaming_selection("http://127.0.0.1:9/v1".to_string());
        selection.capabilities.context_window_tokens = Some(32_000);
        selection.max_output_tokens = 2048;

        let runtime = AgentRuntimeBuilder::new()
            .session_store(SessionStore::memory_only())
            .provider_resolver(Box::new(DummyResolver(selection)))
            .tool_executor(Box::new(NoopExecutor))
            .build();
        let sessions = runtime.sessions_handle();
        let sid = "hop-prestep-pending-results";
        seed_overflow_session_history(&sessions, sid);

        let input = test_turn_input(sid, "hop1");
        let mut prepared = runtime
            .rebuild_prepared_turn_after_compaction(&input, true, None, None)
            .expect("prepare");
        let initial_gen = prepared.surface_replace_generation;
        {
            let mut store = sessions.write().unwrap();
            store.commit_compaction(
                Some(sid),
                vec![wrap_summary_to_message("<session_summary>synced on hop 1</session_summary>")],
                vec![json!({
                    "role": "user",
                    "content": "<session_summary>synced on hop 1</session_summary>"
                })],
                "<session_summary>synced on hop 1</session_summary>".to_string(),
            );
        }

        let mut provider_meta = provider_event_meta(&prepared.provider);
        let mut context_obs = prepared.build_context_observation.clone();
        // Hop 1: accumulated_messages is empty, but pending tool output pushes hop > 13_568 threshold.
        let mut accumulated = Vec::new();
        let pending_results = vec![ToolResult {
            tool_name: "read".to_string(),
            status: "ok".to_string(),
            output: "r".repeat(60_000),
            duration_ms: 1,
            images: Vec::new(),
        }];
        let mut state = FollowupCompactionState::new(initial_gen);

        let compacted = runtime.prepare_hop_boundary_compaction(
            RebindTrim::Untrimmed,
            &input,
            EmptyInputMode::RejectEmpty,
            None,
            &[],
            &prepared.provider,
            &mut prepared.planning_request,
            &mut provider_meta,
            &mut context_obs,
            &prepared.tools,
            &mut accumulated,
            &[],
            &pending_results,
            &mut state,
        );
        assert!(compacted, "large pending tool result on hop 1 must trigger pre-step check");
        assert!(state.surface_generation > initial_gen);
    }

    #[test]
    fn restore_accumulated_after_steer_rebuilds_when_generation_advanced() {
        let selection = make_streaming_selection("http://127.0.0.1:9/v1".to_string());
        let provider = ProviderManager::new(selection);
        let runtime = AgentRuntimeBuilder::new()
            .session_store(SessionStore::memory_only())
            .tool_executor(Box::new(NoopExecutor))
            .build();
        let input = test_turn_input("steer-gen-mismatch", "hello");
        let prepared = runtime
            .rebuild_prepared_turn_after_compaction(&input, true, None, Some(&provider))
            .expect("prepare");

        // Same generation restores pre_acc verbatim.
        let mut acc = vec![json!({"role": "user", "content": "mutated"})];
        let pre_acc = vec![json!({"role": "user", "content": "original"})];
        restore_accumulated_after_steer(&provider, &prepared.planning_request, &[], &mut acc, pre_acc.clone(), 0, 0);
        assert_eq!(acc, pre_acc);

        // Advanced generation with empty prior_batches clears stale pre_acc rather than restoring old gen.
        let mut acc2 = vec![json!({"role": "user", "content": "new gen"})];
        restore_accumulated_after_steer(&provider, &prepared.planning_request, &[], &mut acc2, pre_acc, 0, 1);
        assert!(acc2.is_empty());
    }
}
