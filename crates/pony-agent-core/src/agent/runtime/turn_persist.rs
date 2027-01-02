// turn_persist: 轮次结果落库、附件保存、失败 trace 构建与 checkpoint 更新。
// 由 runtime/mod.rs 的 AgentRuntime 巨型 impl 拆分而来，行为与结构保持一致。
use super::{TurnToolActivity, ProviderEventMeta, AgentRuntime, TokenUsage, Value, SessionAttachment, PersistedTurnOutcome, HistoryMessageKind, TurnTraceRecord, token_usage_parts, TurnTraceStep, ModelHopTraceContent, ProviderCallCacheRecord, HookTraceRecord, BuildContextObservation, build_persisted_trace_timeline_with_provider_calls, build_turn_trace_title, TurnEventSink, ExecutionControlRegistry, TurnInput, TurnInputImage, CANCELLED_TURN_MESSAGE, TurnResult, build_failed_turn_result_with_hooks, build_persisted_trace_timeline, TurnEventEnvelope};
// PA-171 C4：失败轮归因（`runtime/mod.rs` 的 glob 未覆盖新增旁路，故在此显式引入）。
use crate::agent::turn_flow::{emit_stream_failed_attributed, FailedTurnAttribution};
// wave-interrupted-turn-resume C1/R3：中断/失败轮收口的闭合结构载体。
use crate::agent::session::interrupted_turn::{ClosedToolStep, PendingToolCall};

/// 工具活动的结果摘要（进闭合结构的结果段 / native tool 结果）：单行、有界。
///
/// 优先取 `result_text`（真实结果），缺失时回落到 `description`（工具自述）；
/// 折叠空白并按 `char` 截断到 [`TOOL_RESULT_SUMMARY_MAX_CHARS`]，避免长输出把承载文本
/// 变成新的上下文炸弹（同一波 NFR：单会话有界）。
fn summarize_tool_activity_result(activity: &TurnToolActivity) -> String {
    const TOOL_RESULT_SUMMARY_MAX_CHARS: usize = 240;
    let raw = activity
        .result_text
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| activity.description.trim());
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= TOOL_RESULT_SUMMARY_MAX_CHARS {
        return collapsed;
    }
    let mut truncated: String = collapsed
        .chars()
        .take(TOOL_RESULT_SUMMARY_MAX_CHARS - 1)
        .collect();
    truncated.push('…');
    truncated
}

/// Wave-7 B001/B003：构造一条账本记录（纯函数，可单测）。
///
/// 语义（契约 G1.3 + L3 B2 修复）：
/// - **usage 缺失**（`input_tokens` 或 `output_tokens` 为 `None`，如失败/取消/部分 provider 不回报）
///   ⇒ `LedgerEntry::unpriced`（`cost_usd = NULL` / `priced = 0`），**绝不用 0 冒充已知成本**；
/// - 模型未命中价格表 ⇒ 同样 `unpriced`；
/// - 只有「真实 usage + 命中价格表」才写 `priced = 1`。
pub(crate) fn build_usage_ledger_entry(
    session_id: &str,
    turn_id: &str,
    meta: &ProviderEventMeta,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_hit_input_tokens: Option<u64>,
    recorded_at_ms: i64,
) -> crate::agent::usage_ledger::LedgerEntry {
    let protocol = crate::agent::cost::ProviderCostProtocol::from_label(&meta.protocol);
    // usage 必须是**真实上报**的：任一 token 字段缺失即视为未计价（不猜、不补 0）。
    let cost = match (input_tokens, output_tokens) {
        (Some(input), Some(output)) => crate::agent::cost::estimate_cost_with_protocol(
            &meta.model,
            input,
            output,
            cache_hit_input_tokens,
            protocol,
        )
        .map(|estimate| estimate.total_cost_usd),
        _ => None,
    };
    let input = input_tokens.unwrap_or(0);
    let output = output_tokens.unwrap_or(0);
    let cache_read = cache_hit_input_tokens.unwrap_or(0);
    match cost {
        Some(cost) => crate::agent::usage_ledger::LedgerEntry::priced(
            session_id,
            turn_id,
            recorded_at_ms,
            &meta.provider_name,
            &meta.model,
            &meta.protocol,
            input,
            output,
            cache_read,
            cost,
        ),
        None => crate::agent::usage_ledger::LedgerEntry::unpriced(
            session_id,
            turn_id,
            recorded_at_ms,
            &meta.provider_name,
            &meta.model,
            &meta.protocol,
            input,
            output,
            cache_read,
        ),
    }
}

/// Wave-5 K2 / B027 C1+C3：持久化 trace 的成本（未知模型 / 缺真实 usage / 无 meta ⇒ `None`）。
///
/// 只基于 provider 真实返回的 usage 计算，禁止本地 token 猜测（契约 K1.3）。
/// B027：改为**委托**单一出口 [`crate::agent::turn_flow::estimate_call_cost_usd`]，
/// 从而按 `provider_meta.protocol` 归一（Anthropic 的 input 不含 cache，不再被减法清空），
/// 并与 wire 侧逐位同值；禁再用固定 OpenAI 口径的 `cost::estimate_cost`。
fn estimate_trace_cost(
    provider_meta: Option<&ProviderEventMeta>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_hit_input_tokens: Option<u64>,
) -> Option<f64> {
    crate::agent::turn_flow::estimate_call_cost_usd(
        provider_meta,
        input_tokens,
        output_tokens,
        cache_hit_input_tokens,
    )
}

impl AgentRuntime {
    /// B219：**completed 轮的历史收口**（成功轮与降级轮的唯一入口）。
    ///
    /// `fallback_reason` 非空（provider 本地兜底收尾 ⇒ 降级轮）时，历史承载文本走
    /// [`Self::build_degraded_turn_close_out`]：与失败/取消轮**同一**检查点真源
    /// （已交付正文 + 已执行步骤 + 「失败原因」行），载体 kind = `Interrupted`；
    /// 正常 completed 轮原样透传（正文 / transcript / `kind = None` 逐字不变）。
    #[expect(clippy::too_many_arguments, reason = "保持既有内部调用签名以维持跨模块契约")]
    pub(crate) fn persist_completed_turn_outcome(
        &self,
        session_id: Option<&str>,
        turn_id: Option<&str>,
        user_message: &str,
        assistant_message: &str,
        provider_name: &str,
        provider_mode: &str,
        token_usage: Option<&TokenUsage>,
        provider_native_transcript: Option<Vec<Value>>,
        attachments: Vec<SessionAttachment>,
        workspace_mode: Option<&str>,
        tool_activities: &[TurnToolActivity],
        fallback_reason: Option<&str>,
    ) -> PersistedTurnOutcome {
        // 降级判据与 `completed_turn_end_reason` 同口径（trim 非空才算降级）。
        let degraded_reason = fallback_reason
            .map(str::trim)
            .filter(|reason| !reason.is_empty());
        let (history_text, history_transcript, history_kind) = match degraded_reason {
            Some(reason) => {
                let (text, transcript) = Self::build_degraded_turn_close_out(
                    user_message,
                    assistant_message,
                    tool_activities,
                    reason,
                    provider_native_transcript,
                );
                // B274：降级轮是「跑完了、降级交付」，不是「没跑完」——
                // 标成 `Interrupted` 会让历史与状态条把降级成功读成中断。
                (text, transcript, Some(HistoryMessageKind::Degraded))
            }
            None => (assistant_message.to_string(), provider_native_transcript, None),
        };
        self.persist_turn_outcome(
            session_id,
            turn_id,
            user_message,
            &history_text,
            provider_name,
            provider_mode,
            token_usage,
            history_transcript,
            attachments,
            workspace_mode,
            history_kind,
        )
    }

    #[expect(clippy::too_many_arguments, reason = "保持既有内部调用签名以维持跨模块契约")]
    pub(crate) fn persist_turn_outcome(
        &self,
        session_id: Option<&str>,
        // A1：本轮 `turn_id` —— 写进 user/assistant 两条历史消息的轮次身份，使
        // `turn_outcome_persisted` 能以历史作为唯一持久化真值源（watchdog 只写 trace）。
        turn_id: Option<&str>,
        user_message: &str,
        assistant_message: &str,
        provider_name: &str,
        provider_mode: &str,
        token_usage: Option<&TokenUsage>,
        provider_native_transcript: Option<Vec<Value>>,
        attachments: Vec<SessionAttachment>,
        workspace_mode: Option<&str>,
        // L2：本轮的 assistant 行是否为运行时合成的中断记录（取消/失败）。
        // 成功轮传 `None`；它坐实「载体种类」，展示层不再嗅探文本。
        assistant_kind: Option<HistoryMessageKind>,
    ) -> PersistedTurnOutcome {
        self.persist_turn_outcome_with_trace(
            session_id,
            turn_id,
            user_message,
            assistant_message,
            None,
            provider_name,
            provider_mode,
            token_usage,
            provider_native_transcript,
            attachments,
            workspace_mode,
            assistant_kind,
            None,
        )
    }

    /// 原子写入一轮历史与可选 `TurnTraceRecord`（同一 `SessionStore` 批事务）。
    ///
    /// 失败/取消轮走本入口后，历史消息、`HistoryNode` 与 trace 行在单事务内同时生效，
    /// 彻底消除「历史节点先提交、trace 后补写或未写导致 `turn_trace_refs` 缺失」的撕裂窗口。
    #[expect(
        clippy::too_many_arguments,
        reason = "atomic turn history and trace commit mirrors full outcome payload"
    )]
    pub(crate) fn persist_turn_outcome_with_trace(
        &self,
        session_id: Option<&str>,
        turn_id: Option<&str>,
        user_message: &str,
        assistant_message: &str,
        provider_meta: Option<&ProviderEventMeta>,
        provider_name: &str,
        provider_mode: &str,
        token_usage: Option<&TokenUsage>,
        provider_native_transcript: Option<Vec<Value>>,
        attachments: Vec<SessionAttachment>,
        workspace_mode: Option<&str>,
        assistant_kind: Option<HistoryMessageKind>,
        trace: Option<TurnTraceRecord>,
    ) -> PersistedTurnOutcome {
        let flush_session_key = session_id.unwrap_or(crate::agent::session::DEFAULT_SESSION_ID);
        if let Err(error) =
            crate::agent::turn_flow::flush_session_buffered_events(flush_session_key)
        {
            pony_observability::otel::log::emit_diagnostic_line(&format!(
                "[pony-agent][runtime] pre-materialization event flush failed: {error}"
            ));
        }
        let ledger_tokens = trace
            .as_ref()
            .map(|t| (t.turn_id.clone(), t.input_tokens, t.output_tokens, t.cache_hit_input_tokens));
        let updated_session = self
            .sessions
            .write()
            .unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            })
            .append_turn_with_kind_and_trace(
                session_id,
                user_message,
                assistant_message,
                provider_native_transcript,
                attachments,
                assistant_kind,
                turn_id,
                trace,
            );
        let retrieved = self.context_builder.retrieve_context_state(
            user_message,
            &[],
            workspace_mode,
            &updated_session,
            None,
            None,
        );
        let session_summary = self.context_builder.build_session_summary(
            self.graph.name(),
            &retrieved,
            provider_name,
            Some(provider_mode),
        );
        let (input_tokens, cache_hit_input_tokens, reasoning_tokens, output_tokens, total_tokens) =
            token_usage_parts(token_usage);
        if let Some((trace_turn_id, trace_in, trace_out, trace_cache)) = ledger_tokens {
            self.append_usage_ledger(
                session_id,
                &trace_turn_id,
                provider_meta,
                trace_in,
                trace_out,
                trace_cache,
            );
        }

        PersistedTurnOutcome {
            session_summary,
            input_tokens,
            cache_hit_input_tokens,
            reasoning_tokens,
            output_tokens,
            total_tokens,
        }
    }

    #[expect(clippy::too_many_arguments, reason = "保持既有内部调用签名以维持跨模块契约")]
    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
    pub(crate) fn build_turn_trace_record(
        session_id: Option<&str>,
        turn_id: &str,
        user_message: &str,
        phase: &str,
        trace_steps: Vec<TurnTraceStep>,
        tool_activities: Vec<TurnToolActivity>,
        model_hop_trace_contents: &[ModelHopTraceContent],
        provider_call_records: Vec<ProviderCallCacheRecord>,
        hook_trace_records: Vec<HookTraceRecord>,
        provider_meta: Option<&ProviderEventMeta>,
        provider_source: Option<String>,
        provider_mode: Option<String>,
        build_context_observation: Option<BuildContextObservation>,
        return_text: Option<String>,
        return_reasoning_content: Option<String>,
        fallback_reason: Option<String>,
        input_tokens: Option<u64>,
        cache_hit_input_tokens: Option<u64>,
        reasoning_tokens: Option<u64>,
        output_tokens: Option<u64>,
        total_tokens: Option<u64>,
        first_token_latency_ms: Option<u64>,
        turn_duration_ms: Option<u64>,
        session_summary: Option<String>,
        error: Option<String>,
    ) -> TurnTraceRecord {
        let error_class = error
            .as_deref()
            .map(|text| crate::agent::retry::classify_error_class(text).to_string());
        let is_provider_fallback = phase == "completed"
            && fallback_reason.as_deref().is_some_and(|reason| {
                !reason.trim().is_empty() && reason.trim() != "turn_failed_no_fallback"
            });
        let provider_fallback = is_provider_fallback.then_some(true);
        let trace_timeline = build_persisted_trace_timeline_with_provider_calls(
            user_message,
            phase,
            provider_meta,
            provider_source.as_deref(),
            provider_mode.as_deref(),
            build_context_observation.as_ref(),
            &tool_activities,
            model_hop_trace_contents,
            return_text.as_deref(),
            return_reasoning_content.as_deref(),
            fallback_reason.as_deref(),
            error.as_deref(),
            input_tokens,
            cache_hit_input_tokens,
            reasoning_tokens,
            output_tokens,
            total_tokens,
            first_token_latency_ms,
            turn_duration_ms,
            &provider_call_records,
        );
        let (degraded, tool_failures) =
            Self::session_trace_health_fields(phase, provider_fallback);
        TurnTraceRecord {
            turn_id: turn_id.to_string(),
            session_id: session_id.map(str::to_string),
            event_id: None,
            trace_id: crate::agent::otel::exported_trace_id(),
            cost_usd: estimate_trace_cost(
                provider_meta,
                input_tokens,
                output_tokens,
                cache_hit_input_tokens,
            ),
            event_type: None,
            event_version: None,
            sequence: None,
            emitted_at_ms: None,
            title: build_turn_trace_title(user_message),
            phase: phase.to_string(),
            trace_steps,
            trace_timeline,
            tool_activities,
            provider_call_records,
            hook_trace_records,
            provider_requested_name: provider_meta.map(|meta| meta.requested_name.clone()),
            provider_name: provider_meta.map(|meta| meta.provider_name.clone()),
            provider_protocol: provider_meta.map(|meta| meta.protocol.clone()),
            provider_model: provider_meta.map(|meta| meta.model.clone()),
            provider_source,
            provider_mode,
            build_context_observation,
            build_context_observation_ref: None,
            session_summary,
            fallback_reason,
            error,
            error_class,
            input_tokens,
            cache_hit_input_tokens,
            reasoning_tokens,
            output_tokens,
            total_tokens,
            first_token_latency_ms,
            turn_duration_ms,
            usage_origin: None,
            context_input_tokens: None,
            input_text: Some(user_message.to_string()),
            output_text: return_text.as_deref().map(str::to_string),
            degraded,
            tool_failures,
            provider_fallback,
            updated_at: 0,
        }
    }

    #[expect(clippy::too_many_arguments, reason = "保持既有内部调用签名以维持跨模块契约")]
    pub(crate) fn persist_turn_trace_with_provider_calls_and_hooks(
        &self,
        session_id: Option<&str>,
        turn_id: &str,
        user_message: &str,
        phase: &str,
        trace_steps: Vec<TurnTraceStep>,
        tool_activities: Vec<TurnToolActivity>,
        model_hop_trace_contents: &[ModelHopTraceContent],
        provider_call_records: Vec<ProviderCallCacheRecord>,
        hook_trace_records: Vec<HookTraceRecord>,
        provider_meta: Option<&ProviderEventMeta>,
        provider_source: Option<String>,
        provider_mode: Option<String>,
        build_context_observation: Option<BuildContextObservation>,
        return_text: Option<String>,
        return_reasoning_content: Option<String>,
        fallback_reason: Option<String>,
        input_tokens: Option<u64>,
        cache_hit_input_tokens: Option<u64>,
        reasoning_tokens: Option<u64>,
        output_tokens: Option<u64>,
        total_tokens: Option<u64>,
        first_token_latency_ms: Option<u64>,
        turn_duration_ms: Option<u64>,
        session_summary: Option<String>,
        error: Option<String>,
    ) {
        let trace_record = Self::build_turn_trace_record(
            session_id,
            turn_id,
            user_message,
            phase,
            trace_steps,
            tool_activities,
            model_hop_trace_contents,
            provider_call_records,
            hook_trace_records,
            provider_meta,
            provider_source,
            provider_mode,
            build_context_observation,
            return_text,
            return_reasoning_content,
            fallback_reason,
            input_tokens,
            cache_hit_input_tokens,
            reasoning_tokens,
            output_tokens,
            total_tokens,
            first_token_latency_ms,
            turn_duration_ms,
            session_summary,
            error,
        );
        let (session_key, mutation) = self
            .sessions
            .write()
            .unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            })
            .record_turn_trace_in_memory(session_id, trace_record);
        self.enqueue_trace_persistence(session_key, mutation);

        self.append_usage_ledger(
            session_id,
            turn_id,
            provider_meta,
            input_tokens,
            output_tokens,
            cache_hit_input_tokens,
        );
    }

    /// Wave-7 B003：把本轮用量写入账本（未知模型 ⇒ `cost_usd = NULL` / `priced = 0`）。
    ///
    /// 计价口径与 K2/K4 完全同源：`cost::estimate_cost_with_protocol`（协议语义归一）。
    fn append_usage_ledger(
        &self,
        session_id: Option<&str>,
        turn_id: &str,
        provider_meta: Option<&ProviderEventMeta>,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cache_hit_input_tokens: Option<u64>,
    ) {
        let Some(session_id) = session_id.filter(|value| !value.trim().is_empty()) else {
            return; // 无会话归属 ⇒ 不入账（避免污染统计）
        };
        let Some(meta) = provider_meta else {
            return; // 无 provider 元数据（未走到模型调用）⇒ 不入账
        };
        let entry = build_usage_ledger_entry(
            session_id,
            turn_id,
            meta,
            input_tokens,
            output_tokens,
            cache_hit_input_tokens,
            crate::agent::usage_ledger::now_epoch_ms(),
        );
        let store = self.sessions.read().unwrap_or_else(|error| {
            tracing::warn!(target: "control_plane", error = %error, "[pony-agent] sessions rwlock poisoned");
            error.into_inner()
        });
        // 失败已在 append_entry_resilient 内降级（warn + spool），这里只吞掉结果。
        let _ = store.append_usage_ledger_entry(&entry);
    }

    /// C1（P1-2 收尾）：把 **OTel 侧同一计数器**回填到会话 trace 记录。
    ///
    /// 口径与根 span 完全一致（**不新建第二份统计**）：
    /// - `tool_failures`：`agent.turn.tool_failures` 的同一计数，`> 0` 才落值；
    /// - `degraded`：`phase == "completed"` **且**（`tool_failures > 0` **或** `provider_fallback`）。
    ///
    /// 返回 `(degraded, tool_failures)`，两个 `Option` 都会被 `TurnTraceRecord` 的
    /// 值敏感序列化过滤（`Some(false)`/`Some(0)` 同样不写键）。
    fn session_trace_health_fields(
        phase: &str,
        provider_fallback: Option<bool>,
    ) -> (Option<bool>, Option<usize>) {
        let failures = crate::agent::otel::active_turn_tool_failures();
        let tool_failures = usize::try_from(failures).ok().filter(|count| *count > 0);
        let fallback_active = provider_fallback == Some(true);
        let degraded =
            (phase == "completed" && (tool_failures.is_some() || fallback_active)).then_some(true);
        (degraded, tool_failures)
    }

    #[expect(clippy::too_many_arguments, reason = "explicit parameter list preserves stable internal/public call-site contract")]
    pub(crate) fn fail_stream_turn_with_hook_dispatch(
        &self,
        sink: &impl TurnEventSink,
        control: &ExecutionControlRegistry,
        session_id: Option<&str>,
        turn_id: &str,
        user_message: &str,
        provider_meta: Option<&ProviderEventMeta>,
        build_context_observation: Option<BuildContextObservation>,
        trace_steps: Vec<TurnTraceStep>,
        tool_activities: Vec<TurnToolActivity>,
        provider_call_records: Vec<ProviderCallCacheRecord>,
        hook_trace_records: Vec<HookTraceRecord>,
        first_token_latency_ms: Option<u64>,
        turn_duration_ms: Option<u64>,
        completed_hops: usize,
        error: String,
        // B017：本轮失败前已产出的 assistant 正文（`None`/全空白 ⇒ 事件正文回落既有占位文案）。
        partial_text: Option<String>,
        // P0：本轮失败前已产生的 native 工具往返（`None` ⇒ 本轮还没进入工具阶段）。
        failed_turn_native_transcript: Option<Vec<Value>>,
    ) {
        // PA-171 C4-S1：归因按「本轮 provider 元数据 + 错误文本」派生（矩阵 §4.2 冻结取值），
        // 三字段**不再写 None**；落盘（checkpoint + trace record）与 wire 事件同源同值。
        self.fail_stream_turn_with_hook_dispatch_impl(
            sink,
            control,
            session_id,
            turn_id,
            user_message,
            provider_meta,
            build_context_observation,
            trace_steps,
            tool_activities,
            provider_call_records,
            hook_trace_records,
            first_token_latency_ms,
            turn_duration_ms,
            completed_hops,
            error,
            partial_text,
            failed_turn_native_transcript,
            None,
            Vec::new(),
        );
    }

    /// PA-171 C4：带**触发方标签**的失败派发（`fallback_reason` 记录触发阶段）。
    ///
    /// 仅 provider 类失败使用：首跳 decision 失败 ⇒ `provider_decision_failed`；
    /// 工具 followup 的模型调用失败 ⇒ `provider_followup_failed`。其它失败（工具/钩子/附件）
    /// 走不带标签的同名入口，`fallback_reason` 保留矩阵冻结值 `turn_failed_no_fallback`。
    #[expect(clippy::too_many_arguments, reason = "保持既有内部调用签名以维持跨模块契约")]
    pub(crate) fn fail_stream_turn_with_hook_dispatch_tagged(
        &self,
        sink: &impl TurnEventSink,
        control: &ExecutionControlRegistry,
        session_id: Option<&str>,
        turn_id: &str,
        user_message: &str,
        provider_meta: Option<&ProviderEventMeta>,
        build_context_observation: Option<BuildContextObservation>,
        trace_steps: Vec<TurnTraceStep>,
        tool_activities: Vec<TurnToolActivity>,
        provider_call_records: Vec<ProviderCallCacheRecord>,
        hook_trace_records: Vec<HookTraceRecord>,
        first_token_latency_ms: Option<u64>,
        turn_duration_ms: Option<u64>,
        completed_hops: usize,
        error: String,
        partial_text: Option<String>,
        // P0：本轮失败前已产生的 native 工具往返（`None` ⇒ 本轮还没进入工具阶段）。
        failed_turn_native_transcript: Option<Vec<Value>>,
        trigger: &'static str,
    ) {
        self.fail_stream_turn_with_hook_dispatch_impl(
            sink,
            control,
            session_id,
            turn_id,
            user_message,
            provider_meta,
            build_context_observation,
            trace_steps,
            tool_activities,
            provider_call_records,
            hook_trace_records,
            first_token_latency_ms,
            turn_duration_ms,
            completed_hops,
            error,
            partial_text,
            failed_turn_native_transcript,
            Some(trigger),
            Vec::new(),
        );
    }

    /// R3（L3-A #6）：失败面**带未执行调用列表**的派发入口（与取消面同构）。
    ///
    /// 只被"批内中止"这一处调用：同一响应里模型宣告了 N 个调用、执行中途被中止/取消时，
    /// 其后的调用既不在 `tool_activities`（没执行）也不在执行栈上——必须显式透传，
    /// 否则它们从续跑上下文里静默消失（"补齐优先于截断"）。
    #[expect(clippy::too_many_arguments, reason = "保持既有内部调用签名以维持跨模块契约")]
    pub(crate) fn fail_stream_turn_with_hook_dispatch_pending(
        &self,
        sink: &impl TurnEventSink,
        control: &ExecutionControlRegistry,
        session_id: Option<&str>,
        turn_id: &str,
        user_message: &str,
        provider_meta: Option<&ProviderEventMeta>,
        build_context_observation: Option<BuildContextObservation>,
        trace_steps: Vec<TurnTraceStep>,
        tool_activities: Vec<TurnToolActivity>,
        provider_call_records: Vec<ProviderCallCacheRecord>,
        hook_trace_records: Vec<HookTraceRecord>,
        first_token_latency_ms: Option<u64>,
        turn_duration_ms: Option<u64>,
        completed_hops: usize,
        error: String,
        partial_text: Option<String>,
        failed_turn_native_transcript: Option<Vec<Value>>,
        pending_calls: Vec<PendingToolCall>,
    ) {
        self.fail_stream_turn_with_hook_dispatch_impl(
            sink,
            control,
            session_id,
            turn_id,
            user_message,
            provider_meta,
            build_context_observation,
            trace_steps,
            tool_activities,
            provider_call_records,
            hook_trace_records,
            first_token_latency_ms,
            turn_duration_ms,
            completed_hops,
            error,
            partial_text,
            failed_turn_native_transcript,
            None,
            pending_calls,
        );
    }

    #[expect(clippy::too_many_arguments, reason = "保持既有内部调用签名以维持跨模块契约")]
    fn fail_stream_turn_with_hook_dispatch_impl(
        &self,
        sink: &impl TurnEventSink,
        control: &ExecutionControlRegistry,
        session_id: Option<&str>,
        turn_id: &str,
        user_message: &str,
        provider_meta: Option<&ProviderEventMeta>,
        build_context_observation: Option<BuildContextObservation>,
        trace_steps: Vec<TurnTraceStep>,
        tool_activities: Vec<TurnToolActivity>,
        provider_call_records: Vec<ProviderCallCacheRecord>,
        hook_trace_records: Vec<HookTraceRecord>,
        first_token_latency_ms: Option<u64>,
        turn_duration_ms: Option<u64>,
        completed_hops: usize,
        error: String,
        partial_text: Option<String>,
        failed_turn_native_transcript: Option<Vec<Value>>,
        trigger: Option<&'static str>,
        // R3（L3-A #6）：失败面同样承接"已宣告未执行"调用（同一次响应里被取消跳过的调用）。
        pending_calls: Vec<PendingToolCall>,
    ) {
        let attribution = match trigger {
            Some(trigger) => FailedTurnAttribution {
                fallback_reason: Some(trigger.to_string()),
                ..FailedTurnAttribution::from_failure(provider_meta, &error)
            },
            None => FailedTurnAttribution::from_failure(provider_meta, &error),
        };
        // P0（真实事故 pa_01a1c4d0）：失败轮同样必须进上下文。
        //
        // 事故形态：上游 LLM 报错 ⇒ 本轮只落 trace + 事件，**历史与 native transcript
        // 都没写**；下一条用户消息进来时 `prepare_turn` 取到的上下文里没有这一轮的任何
        // 痕迹（原话、已执行工具、已得结果全部消失），模型只能从头再问一遍。
        //
        // 收口口径与取消轮（`persist_cancelled_turn_outcome`）一致：历史侧写
        // 「user 原话 + 中断检查点」，native 侧写「user + 已闭合工具往返 + 中断标记」。
        // 为什么两层都要写：native 会话的 prompt 只取 transcript（历史层不进 prompt），
        // 只写历史等于没写；遗留会话反之。两层都写才是「两条 provider 路径都续得上」。
        let (assistant_message, transcript) = Self::build_failed_turn_close_out(
            user_message,
            &tool_activities,
            partial_text.as_deref(),
            &error,
            failed_turn_native_transcript,
            pending_calls,
        );
        self.update_execution_checkpoint(
            control,
            turn_id,
            "failed",
            provider_meta,
            completed_hops,
            None,
            &trace_steps,
            &tool_activities,
            attribution.provider_source.as_deref(),
            attribution.provider_mode.as_deref(),
            attribution.fallback_reason.as_deref(),
            Some("failed"),
            Some(&error),
        );
        let trace_record = Self::build_turn_trace_record(
            session_id,
            turn_id,
            user_message,
            "failed",
            trace_steps.clone(),
            tool_activities.clone(),
            &[],
            provider_call_records.clone(),
            hook_trace_records.clone(),
            provider_meta,
            attribution.provider_source.clone(),
            attribution.provider_mode.clone(),
            build_context_observation.clone(),
            None,
            None,
            attribution.fallback_reason.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            turn_duration_ms,
            None,
            Some(error.clone()),
        );
        self.persist_turn_outcome_with_trace(
            session_id,
            Some(turn_id),
            user_message,
            &assistant_message,
            provider_meta,
            provider_meta.map_or("runtime", |meta| meta.provider_name.as_str()),
            "failed",
            None,
            transcript,
            Vec::new(),
            None,
            Some(HistoryMessageKind::Error),
            Some(trace_record),
        );
        emit_stream_failed_attributed(
            sink,
            turn_id.to_string(),
            provider_meta,
            trace_steps,
            Some(tool_activities),
            first_token_latency_ms,
            turn_duration_ms,
            build_context_observation,
            None,
            Some(provider_call_records),
            Some(hook_trace_records),
            error,
            session_id.map(str::to_string),
            // B017：调用方（`handle_stream_tool_turn` 等）把「本轮已产出正文」透传进来，
            // 失败事件因此不再只剩占位文案；`None` 时仍是既有 `This turn failed.`（兼容锁）。
            partial_text,
            attribution,
        );
    }

    pub(crate) fn save_input_attachments(
        &self,
        input: &TurnInput,
    ) -> Result<Vec<SessionAttachment>, String> {
        self.save_input_attachments_for_session(input.session_id.as_deref(), &input.images)
    }

    pub(crate) fn save_input_attachments_for_session(
        &self,
        session_id: Option<&str>,
        images: &[TurnInputImage],
    ) -> Result<Vec<SessionAttachment>, String> {
        let Some(session_id) = session_id else {
            return Ok(Vec::new());
        };
        self.sessions
            .write()
            .unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            })
            .save_input_attachments(session_id, images)
    }

    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
    fn build_failed_turn_close_out(
        user_message: &str,
        tool_activities: &[TurnToolActivity],
        partial_text: Option<&str>,
        error: &str,
        provider_native_transcript: Option<Vec<Value>>,
        pending_calls: Vec<PendingToolCall>,
    ) -> (String, Option<Vec<Value>>) {
        let checkpoint_tools: Vec<String> = tool_activities
            .iter()
            .map(|activity| {
                if activity.description.trim().is_empty() {
                    activity.name.clone()
                } else {
                    format!("{} {}", activity.name, activity.description.trim())
                }
            })
            .collect();
        let (assistant_message, transcript) = Self::build_interrupted_turn_close_out(
            user_message,
            partial_text.unwrap_or_default(),
            &checkpoint_tools,
            tool_activities,
            &pending_calls,
            Some(error),
            provider_native_transcript,
        );
        let assistant_message = if assistant_message.trim().is_empty() {
            error.to_string()
        } else {
            assistant_message
        };
        (assistant_message, transcript)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "inline failed turn closeout forwards full telemetry and trace context"
    )]
    pub(super) fn persist_failed_inline_turn_with_trace(
        &self,
        session_id: Option<&str>,
        turn_id: &str,
        user_message: &str,
        partial_text: Option<&str>,
        provider_meta: Option<&ProviderEventMeta>,
        provider_source: Option<String>,
        provider_mode: Option<String>,
        fallback_reason: Option<String>,
        build_context_observation: Option<BuildContextObservation>,
        trace_steps: Vec<TurnTraceStep>,
        provider_call_records: Vec<ProviderCallCacheRecord>,
        hook_trace_records: Vec<HookTraceRecord>,
        first_token_latency_ms: Option<u64>,
        turn_duration_ms: Option<u64>,
        error: String,
    ) {
        let (assistant_message, transcript) =
            Self::build_failed_turn_close_out(user_message, &[], partial_text, &error, None, Vec::new());
        let trace_record = Self::build_turn_trace_record(
            session_id,
            turn_id,
            user_message,
            "failed",
            trace_steps,
            Vec::new(),
            &[],
            provider_call_records,
            hook_trace_records,
            provider_meta,
            provider_source,
            provider_mode,
            build_context_observation,
            None,
            None,
            fallback_reason,
            None,
            None,
            None,
            None,
            None,
            first_token_latency_ms,
            turn_duration_ms,
            None,
            Some(error),
        );
        self.persist_turn_outcome_with_trace(
            session_id,
            Some(turn_id),
            user_message,
            &assistant_message,
            provider_meta,
            provider_meta.map_or("runtime", |meta| meta.provider_name.as_str()),
            "failed",
            None,
            transcript,
            Vec::new(),
            None,
            Some(HistoryMessageKind::Error),
            Some(trace_record),
        );
    }

    /// 中断/失败轮收口的**唯一生产出口**（C1/C7 + RC1 的写侧接线）。
    pub(crate) fn build_interrupted_turn_close_out(
        user_message: &str,
        prior_assistant_text: &str,
        header_step_lines: &[String],
        tool_activities: &[TurnToolActivity],
        pending_calls: &[PendingToolCall],
        failure_reason: Option<&str>,
        legacy_transcript: Option<Vec<Value>>,
    ) -> (String, Option<Vec<Value>>) {
        let closed_steps: Vec<ClosedToolStep> = tool_activities
            .iter()
            .map(|activity| ClosedToolStep {
                name: activity.name.clone(),
                result_summary: summarize_tool_activity_result(activity),
            })
            .collect();
        let assistant_text =
            crate::agent::session::interrupted_turn::interrupted_turn_assistant_text_with_header_steps(
                prior_assistant_text,
                header_step_lines,
                &closed_steps,
                pending_calls,
                failure_reason,
            );
        // transcript 取用顺序（L3-A #5）：
        // 1) 调用方已有**真实闭合 hop 片段**（协议族原生形态，含真实 call_id / arguments /
        //    完整结果）⇒ 优先保留，只用合成片段补齐它没有的"已宣告未执行"调用；
        // 2) 没有真实片段 ⇒ 用合成闭合片段（含本轮 user 原话、已闭合步骤与未开始调用）；
        // 3) 两者皆无 ⇒ None（由文本承载回退）。
        // 反例（修正前）：`closure.or(legacy)` 会让 240 字符截断的合成摘要覆盖真实结果尾部；
        // 传入空串 `""` 会让合成片段丢失 user 边界，导致跨轮对齐/裁剪把本轮上下文丢弃。
        let transcript = match legacy_transcript {
            Some(mut legacy) => {
                crate::agent::session::interrupted_turn::append_pending_closures_to_transcript(
                    &mut legacy,
                    prior_assistant_text,
                    pending_calls,
                );
                Some(legacy)
            }
            None => crate::agent::session::interrupted_turn::interrupted_turn_transcript_closure(
                user_message,
                prior_assistant_text,
                &closed_steps,
                pending_calls,
            ),
        };
        (assistant_text, transcript)
    }

    #[expect(clippy::too_many_arguments, reason = "explicit parameter list preserves stable internal/public call-site contract")]
    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
    pub(crate) fn persist_cancelled_turn_outcome(
        &self,
        session_id: Option<&str>,
        // A1：取消轮同样把 `turn_id` 写进历史消息（gate 的历史腿唯一判据）。
        turn_id: Option<&str>,
        user_message: &str,
        provider_meta: Option<&ProviderEventMeta>,
        attachments: Vec<SessionAttachment>,
        workspace_mode: Option<&str>,
        prior_assistant_text: &str,
        // C1（接线）：本轮的**全量工具活动**（含 `result_text`）——结果不再是装饰。
        tool_activities: Vec<TurnToolActivity>,
        // R3（接线）：模型已宣告但未执行/未返回的调用（补 error 结果，显式"结果未知"）。
        pending_calls: Vec<PendingToolCall>,
        // L1：本轮已闭合的工具往返 → native transcript 片段（无往返 ⇒ `None`）。
        provider_native_transcript: Option<Vec<Value>>,
    ) -> PersistedTurnOutcome {
        // wave-tui-session-resilience C5 + wave-interrupted-turn-resume C1/R3：中断轮次把
        // 已落盘正文 + 已闭合结果 + 未开始事实投影为闭合结构；全空时回落既有占位文案。
        // 头部步骤行沿用既有「name + description」检查点格式（历史断言依赖该格式），
        // 结果段/未开始段由同一批活动与 pending 列表投影。
        let header_step_lines: Vec<String> = tool_activities
            .iter()
            .map(|activity| {
                if activity.description.trim().is_empty() {
                    activity.name.clone()
                } else {
                    format!("{} {}", activity.name, activity.description.trim())
                }
            })
            .collect();
        let (assistant_message, transcript) = Self::build_interrupted_turn_close_out(
            user_message,
            prior_assistant_text,
            &header_step_lines,
            &tool_activities,
            &pending_calls,
            None,
            provider_native_transcript,
        );
        let assistant_message = if assistant_message.trim().is_empty() {
            CANCELLED_TURN_MESSAGE.to_string()
        } else {
            assistant_message
        };
        self.persist_turn_outcome(
            session_id,
            turn_id,
            user_message,
            &assistant_message,
            provider_meta.map_or("runtime", |meta| meta.provider_name.as_str()),
            "cancelled",
            None,
            transcript,
            attachments,
            workspace_mode,
            Some(HistoryMessageKind::Cancelled),
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "cancelled turn closeout forwards full telemetry and trace context"
    )]
    pub(crate) fn persist_cancelled_turn_outcome_with_trace(
        &self,
        session_id: Option<&str>,
        turn_id: &str,
        user_message: &str,
        provider_meta: Option<&ProviderEventMeta>,
        attachments: Vec<SessionAttachment>,
        workspace_mode: Option<&str>,
        prior_assistant_text: &str,
        tool_activities: Vec<TurnToolActivity>,
        pending_calls: &[PendingToolCall],
        provider_native_transcript: Option<Vec<Value>>,
        trace_steps: Vec<TurnTraceStep>,
        build_context_observation: Option<BuildContextObservation>,
        first_token_latency_ms: Option<u64>,
        turn_duration_ms: Option<u64>,
        error: String,
    ) -> PersistedTurnOutcome {
        let header_step_lines: Vec<String> = tool_activities
            .iter()
            .map(|activity| {
                if activity.description.trim().is_empty() {
                    activity.name.clone()
                } else {
                    format!("{} {}", activity.name, activity.description.trim())
                }
            })
            .collect();
        let (assistant_message, transcript) = Self::build_interrupted_turn_close_out(
            user_message,
            prior_assistant_text,
            &header_step_lines,
            &tool_activities,
            pending_calls,
            None,
            provider_native_transcript,
        );
        let assistant_message = if assistant_message.trim().is_empty() {
            CANCELLED_TURN_MESSAGE.to_string()
        } else {
            assistant_message
        };
        let provider_name = provider_meta
            .map_or("runtime", |meta| meta.provider_name.as_str());
        let pre_snapshot = {
            let key = session_id.unwrap_or(crate::agent::session::DEFAULT_SESSION_ID);
            self.sessions
                .read()
                .ok()
                .map(|s| s.snapshot_at_readonly(Some(key), None, &[]))
        };
        let session_summary = pre_snapshot.as_ref().map(|session| {
            let retrieved = self.context_builder.retrieve_context_state(
                user_message,
                &[],
                workspace_mode,
                session,
                None,
                None,
            );
            self.context_builder.build_session_summary(
                self.graph.name(),
                &retrieved,
                provider_name,
                Some("cancelled"),
            )
        });
        let trace_record = Self::build_turn_trace_record(
            session_id,
            turn_id,
            user_message,
            "cancelled",
            trace_steps,
            tool_activities,
            &[],
            Vec::new(),
            Vec::new(),
            provider_meta,
            None,
            None,
            build_context_observation,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            first_token_latency_ms,
            turn_duration_ms,
            session_summary,
            Some(error),
        );
        self.persist_turn_outcome_with_trace(
            session_id,
            Some(turn_id),
            user_message,
            &assistant_message,
            provider_meta,
            provider_name,
            "cancelled",
            None,
            transcript,
            attachments,
            workspace_mode,
            Some(HistoryMessageKind::Cancelled),
            Some(trace_record),
        )
    }

    /// 未抢到 `running → cancelled` 终态权时的原子落盘/升级兜底：
    /// 在单次 `sessions` 写锁内判断 `turn_id` 是否已落盘，避免读锁-写锁 TOCTOU：
    /// - 尚未落盘 ⇒ 补写取消轮次历史、transcript 与 trace（不派发第二条终态事件）；
    /// - 已有合成落盘且本调用携带真实 `hop_records` ⇒ 原地升级尾部轮次。
    #[expect(
        clippy::too_many_arguments,
        reason = "suppressed cancelled turn closeout forwards full telemetry and trace context"
    )]
    pub(crate) fn persist_or_upgrade_suppressed_cancelled_turn_with_trace(
        &self,
        session_id: Option<&str>,
        turn_id: &str,
        user_message: &str,
        provider_meta: Option<&ProviderEventMeta>,
        prior_assistant_text: &str,
        tool_activities: Vec<TurnToolActivity>,
        pending_calls: &[PendingToolCall],
        provider_native_transcript: Option<Vec<Value>>,
        trace_steps: Vec<TurnTraceStep>,
        build_context_observation: Option<BuildContextObservation>,
        first_token_latency_ms: Option<u64>,
        turn_duration_ms: Option<u64>,
        error: String,
    ) {
        let has_real_transcript = provider_native_transcript.is_some();
        let header_step_lines: Vec<String> = tool_activities
            .iter()
            .map(|activity| {
                if activity.description.trim().is_empty() {
                    activity.name.clone()
                } else {
                    format!("{} {}", activity.name, activity.description.trim())
                }
            })
            .collect();
        let (assistant_message, transcript) = Self::build_interrupted_turn_close_out(
            user_message,
            prior_assistant_text,
            &header_step_lines,
            &tool_activities,
            pending_calls,
            None,
            provider_native_transcript,
        );
        let assistant_message = if assistant_message.trim().is_empty() {
            CANCELLED_TURN_MESSAGE.to_string()
        } else {
            assistant_message
        };
        let trace_record = Self::build_turn_trace_record(
            session_id,
            turn_id,
            user_message,
            "cancelled",
            trace_steps,
            tool_activities,
            &[],
            Vec::new(),
            Vec::new(),
            provider_meta,
            None,
            None,
            build_context_observation,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            first_token_latency_ms,
            turn_duration_ms,
            None,
            Some(error),
        );
        let mut store = self.sessions.write().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
            e.into_inner()
        });
        if store.has_turn_in_history(session_id, turn_id) {
            if has_real_transcript {
                if let Some(real_transcript) = transcript {
                    let upgraded = store.upgrade_trailing_interrupted_turn_with_trace(
                        session_id,
                        turn_id,
                        user_message,
                        &assistant_message,
                        real_transcript,
                        Some(trace_record),
                    );
                    if !upgraded {
                        tracing::debug!(
                            target: "control_plane",
                            turn_id,
                            "[pony-agent] skipped trailing cancelled turn upgrade (already upgraded or non-trailing)"
                        );
                    }
                }
            }
            return;
        }
        if let Err(err) = store.append_turn_with_kind_and_trace_fallible(
            session_id,
            user_message,
            &assistant_message,
            transcript,
            Vec::new(),
            Some(HistoryMessageKind::Cancelled),
            Some(turn_id),
            Some(trace_record),
        ) {
            tracing::warn!(
                target: "control_plane",
                turn_id,
                error = %err,
                "[pony-agent] suppressed cancelled turn closeout failed to persist"
            );
        }
    }

    /// 过闸门失败派发在未抢到 `running → failed` 终态权时的静默持久化兜底：
    /// 不派发第二条 `turn:failed`、不改写终态 checkpoint；在单次 `sessions` 写锁内判断：
    /// - 若历史尚无该 `turn_id` 痕迹，则遵循已获胜终态（`cancelled` vs `failed`）补写历史与 native transcript；
    /// - 若已被监督者/watchdog 先行写入合成版且本调用携带真实 `hop_records`，则原地升级尾部 transcript。
    #[expect(
        clippy::too_many_arguments,
        reason = "suppressed failed turn closeout forwards full telemetry and trace context"
    )]
    pub(crate) fn persist_suppressed_failed_turn_closeout(
        &self,
        control: &ExecutionControlRegistry,
        session_id: Option<&str>,
        turn_id: &str,
        user_message: &str,
        provider_meta: Option<&ProviderEventMeta>,
        build_context_observation: Option<BuildContextObservation>,
        trace_steps: Vec<TurnTraceStep>,
        tool_activities: Vec<TurnToolActivity>,
        provider_call_records: Vec<ProviderCallCacheRecord>,
        hook_trace_records: Vec<HookTraceRecord>,
        turn_duration_ms: Option<u64>,
        error: String,
        partial_text: Option<&str>,
        failed_turn_native_transcript: Option<Vec<Value>>,
        pending_calls: Vec<PendingToolCall>,
        trigger: Option<&'static str>,
    ) {
        let has_real_transcript = failed_turn_native_transcript.is_some();
        let winning_is_cancelled = control
            .load_checkpoint(Some(turn_id), None)
            .is_some_and(|cp| cp.status == "cancelled");
        let (phase, history_kind) = if winning_is_cancelled {
            ("cancelled", HistoryMessageKind::Cancelled)
        } else {
            ("failed", HistoryMessageKind::Error)
        };
        let attribution = match trigger {
            Some(trigger) => FailedTurnAttribution {
                fallback_reason: Some(trigger.to_string()),
                ..FailedTurnAttribution::from_failure(provider_meta, &error)
            },
            None => FailedTurnAttribution::from_failure(provider_meta, &error),
        };
        let (assistant_message, transcript) = Self::build_failed_turn_close_out(
            user_message,
            &tool_activities,
            partial_text,
            &error,
            failed_turn_native_transcript,
            pending_calls,
        );
        let trace_record = Self::build_turn_trace_record(
            session_id,
            turn_id,
            user_message,
            phase,
            trace_steps,
            tool_activities,
            &[],
            provider_call_records,
            hook_trace_records,
            provider_meta,
            attribution.provider_source,
            attribution.provider_mode,
            build_context_observation,
            None,
            None,
            attribution.fallback_reason,
            None,
            None,
            None,
            None,
            None,
            None,
            turn_duration_ms,
            None,
            Some(error),
        );
        let mut store = self.sessions.write().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
            e.into_inner()
        });
        if store.has_turn_in_history(session_id, turn_id) {
            if has_real_transcript {
                if let Some(transcript) = transcript {
                    let upgraded = store.upgrade_trailing_interrupted_turn_with_trace(
                        session_id,
                        turn_id,
                        user_message,
                        &assistant_message,
                        transcript,
                        Some(trace_record),
                    );
                    if !upgraded {
                        tracing::debug!(
                            target: "control_plane",
                            turn_id,
                            "[pony-agent] skipped trailing failed turn upgrade (already upgraded or non-trailing)"
                        );
                    }
                }
            }
            return;
        }
        if let Err(err) = store.append_turn_with_kind_and_trace_fallible(
            session_id,
            user_message,
            &assistant_message,
            transcript,
            Vec::new(),
            Some(history_kind),
            Some(turn_id),
            Some(trace_record),
        ) {
            tracing::warn!(
                target: "control_plane",
                turn_id,
                error = %err,
                "[pony-agent] suppressed failed turn closeout failed to persist"
            );
        }
    }

    /// B219：**降级轮**（provider 本地兜底收尾，`fallback_reason` 非空）的历史承载文本与
    /// native transcript 片段。
    ///
    /// 与失败/取消轮共用**同一个**收口真源 [`Self::build_interrupted_turn_close_out`]：
    /// 已交付正文 + 已执行步骤（`name + description`，历史断言依赖该格式）+ 一行
    /// `失败原因：<fallback_reason>`（由 `failed_turn_checkpoint_text` 折叠成单行）。
    /// 本函数**不新写任何文案**——降级轮的检查点与失败轮逐字同构，差别只在原因来源。
    pub(crate) fn build_degraded_turn_close_out(
        user_message: &str,
        prior_assistant_text: &str,
        tool_activities: &[TurnToolActivity],
        failure_reason: &str,
        legacy_transcript: Option<Vec<Value>>,
    ) -> (String, Option<Vec<Value>>) {
        let header_step_lines: Vec<String> = tool_activities
            .iter()
            .map(|activity| {
                if activity.description.trim().is_empty() {
                    activity.name.clone()
                } else {
                    format!("{} {}", activity.name, activity.description.trim())
                }
            })
            .collect();
        // 降级轮的调用都已结算（无「已宣告未执行」），pending_calls 恒为空。
        Self::build_interrupted_turn_close_out(
            user_message,
            prior_assistant_text,
            &header_step_lines,
            tool_activities,
            &[],
            Some(failure_reason),
            legacy_transcript,
        )
    }

    #[expect(clippy::unused_self, reason = "保持方法接收者签名以维持模块接口一致性")]
    pub(crate) fn fail_sync_turn_result(
        &self,
        provider_meta: Option<&ProviderEventMeta>,
        user_message: String,
        trace_steps: Vec<TurnTraceStep>,
        tool_activities: Vec<TurnToolActivity>,
        hook_trace_records: Vec<HookTraceRecord>,
        error: String,
    ) -> TurnResult {
        build_failed_turn_result_with_hooks(
            provider_meta,
            user_message,
            error,
            trace_steps,
            tool_activities,
            hook_trace_records,
        )
    }

    pub(crate) fn failed_trace_steps_for_tool_activities(
        &self,
        tool_activities: &[TurnToolActivity],
    ) -> Vec<TurnTraceStep> {
        if tool_activities.is_empty() {
            return self.telemetry_builder.failed_trace_before_tool();
        }
        let all_tools_ok = tool_activities
            .iter()
            .all(|activity| activity.status != "error");
        self.telemetry_builder.failed_trace_after_tool(all_tools_ok)
    }

    #[expect(clippy::too_many_arguments, reason = "保持既有内部调用签名以维持跨模块契约")]
    pub(crate) fn persist_failed_sync_turn_trace_with_hooks(
        &self,
        session_id: Option<&str>,
        turn_id: &str,
        user_message: &str,
        provider_meta: Option<&ProviderEventMeta>,
        trace_steps: Vec<TurnTraceStep>,
        tool_activities: Vec<TurnToolActivity>,
        provider_call_records: Vec<ProviderCallCacheRecord>,
        hook_trace_records: Vec<HookTraceRecord>,
        provider_source: Option<String>,
        provider_mode: Option<String>,
        build_context_observation: Option<BuildContextObservation>,
        fallback_reason: Option<String>,
        first_token_latency_ms: Option<u64>,
        turn_duration_ms: Option<u64>,
        error: String,
    ) {
        let error_message = error;
        // PA-171 C4-S3：失败轮落盘归类（与 wire 事件同源同值）。
        let error_class =
            Some(crate::agent::retry::classify_error_class(error_message.as_str()).to_string());
        let assistant_message = error_message.clone();
        let trace_timeline = build_persisted_trace_timeline_with_provider_calls(
            user_message,
            "failed",
            provider_meta,
            provider_source.as_deref(),
            provider_mode.as_deref(),
            build_context_observation.as_ref(),
            &tool_activities,
            &[],
            None,
            None,
            fallback_reason.as_deref(),
            Some(error_message.as_str()),
            None,
            None,
            None,
            None,
            None,
            first_token_latency_ms,
            turn_duration_ms,
            // Wave-15 R2：失败轮同样按序号写入已发生调用的 per-call 指标。
            &provider_call_records,
        );
        // C1：失败轮的健康度字段（同一 OTel 计数器；phase="failed" ⇒ degraded=None）。
        let failed_turn_health = Self::session_trace_health_fields("failed", None);
        self.sessions
            .write()
            .unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            })
            .append_failed_turn(
                session_id,
                user_message,
                &assistant_message,
                TurnTraceRecord {
                    turn_id: turn_id.to_string(),
                    session_id: session_id.map(str::to_string),
                    event_id: None,
                    // Wave-4.1 A6：导出态 trace_id（门禁关闭/未采样/本地降级时一律 None）——
                    // 由当前 turn 的 otel 守卫在本调用栈上下文中登记，这里按同一上下文读取。
                    trace_id: crate::agent::otel::exported_trace_id(),
                    // Wave-5 K2：失败/取消轮无有效 usage ⇒ 成本键缺席。
                    cost_usd: None,
                    event_type: None,
                    event_version: None,
                    sequence: None,
                    emitted_at_ms: None,
                    title: build_turn_trace_title(user_message),
                    phase: "failed".to_string(),
                    trace_steps,
                    trace_timeline,
                    tool_activities,
                    provider_call_records,
                    hook_trace_records,
                    provider_requested_name: provider_meta.map(|meta| meta.requested_name.clone()),
                    provider_name: provider_meta.map(|meta| meta.provider_name.clone()),
                    provider_protocol: provider_meta.map(|meta| meta.protocol.clone()),
                    provider_model: provider_meta.map(|meta| meta.model.clone()),
                    provider_source,
                    provider_mode,
                    build_context_observation,
                    build_context_observation_ref: None,
                    session_summary: Some(error_message.clone()),
                    fallback_reason,
                    error: Some(error_message),
                    error_class,
                    input_tokens: None,
                    cache_hit_input_tokens: None,
                    reasoning_tokens: None,
                    output_tokens: None,
                    total_tokens: None,
                    first_token_latency_ms,
                    turn_duration_ms,
                    // wave-54 C3/C4：来源/上下文口径由 store 侧按 per-call records 派生。
                    usage_origin: None,
                    context_input_tokens: None,
                    input_text: Some(user_message.to_string()),
                    output_text: None,
                    // C1：失败轮同样取同一 OTel 计数；`phase="failed"` ⇒ degraded 天然为 None
                    // （与根 span 语义一致：degraded 只在「有工具失败但轮次 completed」时成立）。
                    degraded: failed_turn_health.0,
                    tool_failures: failed_turn_health.1,
                    // B219：失败轮不写 provider 兜底事实（降级终态只在 completed 路径派生）。
                    provider_fallback: None,
                    updated_at: 0,
                },
            );
    }

    /// watchdog 兜底失败落盘（契约 watchdog-fix backend 必需行为 1+2）：
    /// 命令面无活 TurnEventSink（命令行拿不到、不可复用 fail_stream_turn_with_hook_dispatch），
    /// 改用 SessionStore::record_turn_trace（按 turn_id 幂等 upsert，重复触发不会重复
    /// append 同 turn）+ update_execution_checkpoint（phase/status='failed'，写入 error）。
    /// 该路径与阻塞 provider 读（provider/mod.rs build_streaming_http_client：15s 建连 +
    /// 180s 读空闲、无总 deadline）
    /// 解耦，前端 watchdog 触发时后端可立即落盘 failed trace。
    ///
    /// trace_steps 为空时用现有 failed 步 `telemetry_builder.failed_trace_before_tool()`。
    #[expect(clippy::too_many_arguments, reason = "保持既有内部调用签名以维持跨模块契约")]
    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
    pub(crate) fn persist_watchdog_failed_turn(
        &self,
        control: &ExecutionControlRegistry,
        session_id: Option<&str>,
        turn_id: &str,
        user_message: &str,
        resolved_turn_user: Option<&str>,
        partial_assistant_text: Option<&str>,
        provider_meta: Option<&ProviderEventMeta>,
        trace_steps: Vec<TurnTraceStep>,
        tool_activities: Vec<TurnToolActivity>,
        provider_source: Option<String>,
        provider_mode: Option<String>,
        completed_hops: usize,
        error: String,
    ) {
        let trace_steps = if trace_steps.is_empty() {
            self.telemetry_builder.failed_trace_before_tool()
        } else {
            trace_steps
        };
        // PA-171 C4-S3：watchdog 失败落盘同样带归类（唯一来源 `classify_error_class`）。
        let error_class =
            Some(crate::agent::retry::classify_error_class(error.as_str()).to_string());
        let trace_timeline = build_persisted_trace_timeline(
            user_message,
            "failed",
            provider_meta,
            provider_source.as_deref(),
            provider_mode.as_deref(),
            None,
            &tool_activities,
            &[],
            None,
            None,
            None,
            Some(error.as_str()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        // 必需行为 1：按 turn_id 幂等 upsert 持久化 failed trace；
        // 若本轮已有真实用户原话或已执行进度且历史尚未落盘，同时把中断检查点与带 user 边界的
        // native transcript 写入历史，避免后续「继续」回滚到上一轮上下文。
        // C1：watchdog 失败落盘同样带健康度字段（同源同口径）。
        let failed_turn_health = Self::session_trace_health_fields("failed", None);
        let trace_record = TurnTraceRecord {
            turn_id: turn_id.to_string(),
            session_id: session_id.map(str::to_string),
            event_id: None,
            // Wave-4.1 A6：导出态 trace_id（门禁关闭/未采样/本地降级时一律 None）——
            // 由当前 turn 的 otel 守卫在本调用栈上下文中登记，这里按同一上下文读取。
            trace_id: crate::agent::otel::exported_trace_id(),
            // Wave-5 K2：失败/取消轮无有效 usage ⇒ 成本键缺席。
            cost_usd: None,
            event_type: None,
            event_version: None,
            sequence: None,
            emitted_at_ms: None,
            title: build_turn_trace_title(user_message),
            phase: "failed".to_string(),
            trace_steps: trace_steps.clone(),
            trace_timeline,
            tool_activities: tool_activities.clone(),
            provider_call_records: Vec::new(),
            hook_trace_records: Vec::new(),
            provider_requested_name: provider_meta.map(|meta| meta.requested_name.clone()),
            provider_name: provider_meta.map(|meta| meta.provider_name.clone()),
            provider_protocol: provider_meta.map(|meta| meta.protocol.clone()),
            provider_model: provider_meta.map(|meta| meta.model.clone()),
            provider_source: provider_source.clone(),
            provider_mode: provider_mode.clone(),
            build_context_observation: None,
            build_context_observation_ref: None,
            session_summary: Some(error.clone()),
            fallback_reason: None,
            error: Some(error.clone()),
            error_class,
            input_tokens: None,
            cache_hit_input_tokens: None,
            reasoning_tokens: None,
            output_tokens: None,
            total_tokens: None,
            first_token_latency_ms: None,
            turn_duration_ms: None,
            // wave-54 C3/C4：失败轮无 per-call records ⇒ 来源未知。
            usage_origin: None,
            context_input_tokens: None,
            input_text: Some(user_message.to_string()),
            output_text: None,
            // C1：失败轮同样取同一 OTel 计数；`phase="failed"` ⇒ degraded 天然为 None
            // （与根 span 语义一致：degraded 只在「有工具失败但轮次 completed」时成立）。
            degraded: failed_turn_health.0,
            tool_failures: failed_turn_health.1,
            // B219：失败轮不写 provider 兜底事实（降级终态只在 completed 路径派生）。
            provider_fallback: None,
            updated_at: 0,
        };
        let mut store = self.sessions.write().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
            e.into_inner()
        });
        let already_persisted = store.has_turn_in_history(session_id, turn_id);
        if !already_persisted {
            if let Some(real_user_message) = resolved_turn_user {
                let (assistant_message, transcript) = Self::build_failed_turn_close_out(
                    real_user_message,
                    &tool_activities,
                    partial_assistant_text,
                    &error,
                    None,
                    Vec::new(),
                );
                if let Err(err) = store.append_turn_with_kind_and_trace_fallible(
                    session_id,
                    real_user_message,
                    &assistant_message,
                    transcript,
                    Vec::new(),
                    Some(HistoryMessageKind::Error),
                    Some(turn_id),
                    Some(trace_record.clone()),
                ) {
                    tracing::warn!(
                        target: "control_plane",
                        turn_id,
                        error = %err,
                        "[pony-agent][watchdog] failed to persist history closeout; falling back to trace only"
                    );
                    store.record_turn_trace(session_id, trace_record);
                }
            } else {
                // 无法确认本轮真实 user 原话时，绝不拿 watchdog_user_message（可能回退自上一轮）
                // 伪造本轮 history / transcript 的 user 边界；仅落盘 failed trace 与 checkpoint。
                store.record_turn_trace(session_id, trace_record);
            }
        }
        drop(store);
        // 必需行为 2：checkpoint phase='failed' / status='failed' / error 写入。
        self.update_execution_checkpoint(
            control,
            turn_id,
            "failed",
            provider_meta,
            completed_hops,
            None,
            &trace_steps,
            &tool_activities,
            provider_source.as_deref(),
            provider_mode.as_deref(),
            None,
            Some("failed"),
            Some(&error),
        );
    }

    pub(crate) fn annotate_sync_terminal_trace_with_envelope(
        &self,
        session_id: Option<&str>,
        turn_id: &str,
        envelope: &TurnEventEnvelope,
    ) {
        let _ = self.annotate_turn_trace_terminal_event(
            session_id,
            turn_id,
            Some(envelope.event_id.clone()),
            Some(envelope.event_type.clone()),
            Some(envelope.event_version.clone()),
            Some(envelope.sequence),
            Some(envelope.emitted_at_ms),
        );
    }

    #[expect(clippy::unused_self, reason = "保持方法接收者签名以维持模块接口一致性")]
    pub(crate) fn apply_terminal_envelope_to_turn_result(
        &self,
        result: &mut TurnResult,
        envelope: &TurnEventEnvelope,
    ) {
        result.event_id = Some(envelope.event_id.clone());
        result.event_type = Some(envelope.event_type.clone());
        result.event_version = Some(envelope.event_version.clone());
        result.sequence = Some(envelope.sequence);
        result.emitted_at_ms = Some(envelope.emitted_at_ms);
    }

    /// 流式入口 prepare 成功后的 `calling_model` 检查点（0 hop、无工具活动、无 source/mode/error）。
    ///
    /// 与 `update_execution_checkpoint` 的内联调用**逐字等价**（参数原样转发），
    /// 抽出自 `start_turn_stream_with_control_and_facts` 以免该入口函数继续膨胀。
    pub(super) fn mark_stream_calling_model_checkpoint(
        &self,
        control: &ExecutionControlRegistry,
        turn_id: &str,
        provider_meta: &ProviderEventMeta,
        trace_steps: &[TurnTraceStep],
    ) {
        self.update_execution_checkpoint(
            control,
            turn_id,
            "calling_model",
            Some(provider_meta),
            0,
            None,
            trace_steps,
            &[],
            None,
            None,
            None,
            Some("running"),
            None,
        );
    }

    #[expect(clippy::too_many_arguments, reason = "explicit parameter list preserves stable internal/public call-site contract")]
    pub(crate) fn update_execution_checkpoint(
        &self,
        control: &ExecutionControlRegistry,
        turn_id: &str,
        phase: &str,
        provider_meta: Option<&ProviderEventMeta>,
        completed_hops: usize,
        active_tool_name: Option<&str>,
        trace_steps: &[TurnTraceStep],
        tool_activities: &[TurnToolActivity],
        provider_source: Option<&str>,
        provider_mode: Option<&str>,
        fallback_reason: Option<&str>,
        status: Option<&str>,
        error: Option<&str>,
    ) {
        control.update(turn_id, |checkpoint| {
            // 若终态已被 C5 监督者或其它终态路径抢占，禁止把非 running 状态覆盖回 running。
            let already_terminal = matches!(
                checkpoint.status.trim().to_ascii_lowercase().as_str(),
                "completed" | "failed" | "cancelled"
            );
            if already_terminal && status == Some("running") {
                return;
            }
            checkpoint.phase = phase.to_string();
            checkpoint.completed_hops = completed_hops;
            checkpoint.max_hops = self.effective_max_tool_hops();
            checkpoint.active_tool_name = active_tool_name.map(str::to_string);
            checkpoint.trace_steps = trace_steps.to_vec();
            checkpoint.tool_activities = tool_activities.to_vec();
            checkpoint.provider_requested_name =
                provider_meta.map(|meta| meta.requested_name.clone());
            checkpoint.provider_name = provider_meta.map(|meta| meta.provider_name.clone());
            checkpoint.provider_protocol = provider_meta.map(|meta| meta.protocol.clone());
            checkpoint.provider_model = provider_meta.map(|meta| meta.model.clone());
            checkpoint.provider_source = provider_source.map(str::to_string);
            checkpoint.provider_mode = provider_mode.map(str::to_string);
            checkpoint.fallback_reason = fallback_reason.map(str::to_string);
            checkpoint.error = error.map(str::to_string);
            if let Some(status) = status {
                checkpoint.status = status.to_string();
            }
        });
    }
}

#[cfg(test)]
mod usage_ledger_entry_tests {
    use super::*;

    fn meta() -> ProviderEventMeta {
        ProviderEventMeta {
            requested_name: "openai".to_string(),
            provider_name: "openai".to_string(),
            protocol: "openai-completions".to_string(),
            model: "gpt-4o".to_string(),
            context_window_tokens: None,
        }
    }

    /// L3 B2：**usage 缺失**的 turn 必须写 `unpriced`（cost=NULL / priced=0），绝不用 0 冒充已知成本。
    #[test]
    fn missing_usage_is_recorded_as_unpriced_not_zero_cost() {
        let entry = build_usage_ledger_entry(
            "sess-b2",
            "turn-b2",
            &meta(),
            None,
            None,
            None,
            1_700_000_000_000,
        );
        assert!(
            entry.cost_usd.is_none(),
            "usage 缺失时 cost_usd 必须为 None（SQL NULL）"
        );
        assert!(!entry.is_priced(), "usage 缺失时 priced 必须为 0");
        // 半缺失（只有 input）同样不得计价。
        let half = build_usage_ledger_entry(
            "sess-b2",
            "turn-b2-half",
            &meta(),
            Some(100),
            None,
            None,
            1_700_000_000_000,
        );
        assert!(half.cost_usd.is_none(), "只有一半 usage 时同样不得计价");
    }

    /// 对照：真实 usage + 已知模型 ⇒ priced，且与 `cost::estimate_cost_with_protocol` 完全同源。
    #[test]
    fn real_usage_is_priced_with_protocol_aware_cost() {
        let entry = build_usage_ledger_entry(
            "sess-b2",
            "turn-priced",
            &meta(),
            Some(1_000),
            Some(500),
            Some(200),
            1_700_000_000_000,
        );
        let expected = crate::agent::cost::estimate_cost_with_protocol(
            "gpt-4o",
            1_000,
            500,
            Some(200),
            crate::agent::cost::ProviderCostProtocol::from_label("openai-completions"),
        )
        .expect("known model")
        .total_cost_usd;
        assert!(entry.is_priced());
        assert_eq!(entry.cost_usd, Some(expected));
        assert_eq!(entry.input_tokens, 1_000);
        assert_eq!(entry.cache_read_tokens, 200);
    }

    /// 未知模型（真实 usage）⇒ 同样 unpriced（G1.3）。
    #[test]
    fn unknown_model_with_usage_is_unpriced() {
        let mut unknown = meta();
        unknown.model = "definitely-not-priced-model".to_string();
        let entry = build_usage_ledger_entry(
            "sess-b2",
            "turn-unknown",
            &unknown,
            Some(10),
            Some(5),
            None,
            1_700_000_000_000,
        );
        assert!(entry.cost_usd.is_none());
        assert!(!entry.is_priced());
    }
}

/// B219：降级轮收口文本的定向断言（纯函数层，不需要 runtime 装配）。
///
/// 接线（`turn_stream.rs` / `turn_sync.rs` 的 completed 分支 → `persist_completed_turn_outcome`）
/// 只做「降级判据 → 本函数」的选择；文本真源由这里钉住：必须是失败/取消轮同形的检查点
/// （前缀 + 已执行步骤 + 单行「失败原因」），且**保留**已交付正文。
#[cfg(test)]
mod degraded_turn_close_out_tests {
    use super::*;

    fn tool_activity(name: &str, description: &str) -> TurnToolActivity {
        TurnToolActivity {
            id: format!("call-{name}"),
            name: name.to_string(),
            canonical_tool_name: None,
            display_name_zh: None,
            status: "ok".to_string(),
            description: description.to_string(),
            arguments_text: None,
            result_text: None,
            duration_seconds: Some(1.0),
            parent_activity_id: None,
            artifacts: None,
            error: None,
            capability_invocation: None,
        }
    }

    #[test]
    fn degraded_close_out_is_interrupt_checkpoint_with_failure_reason() {
        // Arrange：已交付正文 + 一条已执行步骤 + 现场型 fallback_reason（多行/超长）。
        let prior = "已排查 8080 端口，结论：被 nginx 占用。";
        let activities = vec![tool_activity("Run", "检查端口监听")];
        let reason = "provider_followup_failed: error sending request\nfor url (https://tokens.ponyjob.top/v1)";

        // Act
        let (text, transcript) =
            AgentRuntime::build_degraded_turn_close_out("排查 8080 端口", prior, &activities, reason, None);

        // Assert 1：检查点前缀（TUI 逐字回放 / is_interrupt_placeholder_text 的判据）。
        assert!(
            crate::agent::session::is_interrupt_placeholder_text(&text),
            "降级轮承载文本必须是中断检查点形态，实际 = {text:?}"
        );
        // Assert 2：已交付正文与步骤行都保留（不因降级丢掉本轮产出）。
        assert!(text.contains(prior), "检查点必须保留已交付正文：{text:?}");
        assert!(text.contains("- Run 检查端口监听"), "检查点必须列已执行步骤：{text:?}");
        // Assert 3：失败原因折叠成**单行**（多行 reason 不得撑破检查点）。
        let reason_lines: Vec<&str> = text.lines().filter(|line| line.contains("失败原因")).collect();
        assert_eq!(reason_lines.len(), 1, "失败原因必须恰好一行：{text:?}");
        assert!(
            reason_lines[0].contains("provider_followup_failed"),
            "失败原因行必须保留原因事实：{text:?}"
        );
        // Assert 4：无步骤时也要有载体（transcript 允许 None，文本不许为空）。
        let (bare, _) = AgentRuntime::build_degraded_turn_close_out("", "", &[], "boom", None);
        assert!(bare.starts_with("[中断轮次检查点"), "空轮次也必须产出检查点：{bare:?}");
        assert!(
            transcript.is_none() || transcript.as_ref().is_some_and(|items| !items.is_empty()),
            "transcript 要么缺省、要么非空片段"
        );
    }

    #[test]
    fn spec2_2m3_turn_trace_record_degraded_and_provider_fallback_unified() {
        let completed_with_fallback = AgentRuntime::build_turn_trace_record(
            Some("sess-2m3"),
            "turn-2m3-1",
            "hello",
            "completed",
            Vec::new(),
            Vec::new(),
            &[],
            Vec::new(),
            Vec::new(),
            None,
            None,
            Some("fallback".to_string()),
            None,
            Some("fallback answer".to_string()),
            None,
            Some("provider_followup_failed: err".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(completed_with_fallback.provider_fallback, Some(true));
        assert_eq!(completed_with_fallback.degraded, Some(true));

        let failed_with_no_fallback = AgentRuntime::build_turn_trace_record(
            Some("sess-2m3"),
            "turn-2m3-2",
            "hello",
            "failed",
            Vec::new(),
            Vec::new(),
            &[],
            Vec::new(),
            Vec::new(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some("turn_failed_no_fallback".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some("provider_timeout".to_string()),
        );
        assert_eq!(failed_with_no_fallback.provider_fallback, None);
        assert_eq!(failed_with_no_fallback.degraded, None);

        let completed_clean = AgentRuntime::build_turn_trace_record(
            Some("sess-2m3"),
            "turn-2m3-3",
            "hello",
            "completed",
            Vec::new(),
            Vec::new(),
            &[],
            Vec::new(),
            Vec::new(),
            None,
            None,
            Some("primary".to_string()),
            None,
            Some("ok".to_string()),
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
            None,
        );
        assert_eq!(completed_clean.provider_fallback, None);
        assert_eq!(completed_clean.degraded, None);
    }
}
