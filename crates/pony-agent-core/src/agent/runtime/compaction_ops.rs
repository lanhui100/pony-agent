// compaction_ops: 手动上下文压缩（斜杠命令 /compact 的 Rust 核心实现）。
//
// 复用 `agent/compression.rs` 的纯数据变换；本模块只负责编排与 IO 纪律：
// - **锁纪律**（契约 C-1 语义 1 / 审查 F2a）：网络调用期间**不持有** `sessions` 读写锁，
//   控制面也不得在持有 `runtime` 读锁时发起调用 ⇒ 流程拆成「短读快照 → 无锁摘要 → 短写回写」。
// - **时长上界**（审查 F2b）：摘要调用在独立线程执行，调用方以**墙钟 deadline** 兜底
//   （半开连接也会按时返回 Err，TUI 不会永久卡在「正在压缩上下文…」）；真流式 provider
//   同时把同一 deadline 接进 `ProviderStreamGuard`，可协作取消。
// - **空摘要**（审查 F3）：摘要为空/仅空白一律 `Err`，绝不用空摘要替换历史报成功。
use super::{Serialize, ToolDefinition, Arc, RwLock, SessionStore, AgentRuntime, ProviderManager, runtime_log, TurnHistoryMessage, SessionSnapshot, Value, ProviderRequest, ProviderMessage};
use crate::agent::capability_bridge::SkillDescriptor;
use crate::agent::compression::{
    apply_compression_with_transcript, build_compression_system_prompt, build_summary_prefix,
    build_summary_suffix, compact_native_transcript_with_summary, compressible_native_transcript,
    estimate_history_tokens, estimate_native_message_tokens, estimate_native_transcript_tokens,
    retain_tokens_for, retained_user_turns as count_retained_user_turns, should_compress_pressure,
    split_history_with_transcript, wrap_summary_to_message, CompressionConfig, ContextPressure,
};
use crate::agent::provider::ProviderStreamGuard;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::mpsc;
use std::time::Duration;

/// 手动压缩摘要调用的墙钟上界（秒）。
///
/// 取值依据：手动压缩是**用户主动等待并阻塞交互**的前台动作，必须显著短于 turn 的
/// 缺省流式上界（`ProviderStreamGuard::DEFAULT_MAX_ELAPSED` = 30min）；provider 侧建连预算
/// 15s、读空闲 180s，60s 既覆盖正常摘要生成（`max_output_tokens = 2048`），又不让半开连接
/// 把 TUI 挂在「正在压缩上下文…」。
pub(super) const COMPACTION_TIMEOUT_SECS: u64 = 60;

/// 超时错误码（调用方可按前缀辨识；不是静默截断，也不谎报成功）。
pub(super) const COMPACTION_TIMEOUT_ERROR_CODE: &str = "compaction_deadline_exceeded";

/// 空摘要错误码（审查 F3：摘要为空 ⇒ 中止，不得改写历史）。
pub(super) const COMPACTION_EMPTY_SUMMARY_ERROR_CODE: &str = "empty_summary";

/// 历史在压缩期间被并发改写（非同源追加）时的错误码：放弃写入而不是覆盖丢数据。
pub(super) const COMPACTION_HISTORY_CHANGED_ERROR_CODE: &str = "compaction_history_changed";

/// 压缩摘要调用意外返回工具调用（含「前言 + tool_call」）时的错误码：拒绝写入以免静默丢历史。
pub(crate) const COMPACTION_UNEXPECTED_TOOL_CALL_ERROR_CODE: &str = "compaction_unexpected_tool_call";

/// Prefix-Fork 压缩摘要默认输出上限（tokens）。
const COMPACTION_MAX_OUTPUT_TOKENS: u32 = 2048;

/// True Prefix-Fork 压缩上下文：与主对话共用同一 `graph_name`、工具面、planner skills 与 `workspace_mode`，
/// 保证压缩请求的 `system` + `tools` 前缀与主对话完全一致，最大化 KV Cache 命中率。
#[derive(Clone)]
pub(crate) struct CompactionPrefixContext {
    pub graph_name: String,
    pub tools: Vec<ToolDefinition>,
    pub planner_skills: Vec<SkillDescriptor>,
    pub harness_mode: pony_protocol::harness_mode::HarnessMode,
    pub workspace_mode: Option<String>,
    /// Wave 3：与主对话共享的轮初冻结能力快照，保障 Prefix-Fork 前缀逐字节一致。
    pub capability_snapshot: Option<crate::agent::capabilities::TurnCapabilitySnapshot>,
}

impl CompactionPrefixContext {
    #[cfg(test)]
    pub(crate) fn minimal_fallback(
        harness_mode: pony_protocol::harness_mode::HarnessMode,
    ) -> Self {
        Self {
            graph_name: "coding".to_string(),
            tools: Vec::new(),
            planner_skills: Vec::new(),
            harness_mode,
            workspace_mode: None,
            capability_snapshot: None,
        }
    }
}

/// 手动压缩结果（前端 / Tauri 序列化契约，camelCase）。
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManualCompactionOutcome {
    pub compacted: bool,
    /// "compacted" | "pruned_tool_results" | "history_too_short" | "below_threshold" | "summary_not_smaller"
    pub reason: String,
    pub compressed_count: usize,
    pub kept_count: usize,
    pub before_tokens: usize,
    pub after_tokens: usize,
}

impl ManualCompactionOutcome {
    fn untouched(reason: &str, before_tokens: usize, kept_count: usize) -> Self {
        Self {
            compacted: false,
            reason: reason.to_string(),
            compressed_count: 0,
            kept_count,
            before_tokens,
            after_tokens: before_tokens,
        }
    }
}

/// 契约 C-7 / 审查 F4：把压缩结果映射为用户可见的 System 消息文案（纯函数，TUI/CLI 共用）。
///
/// 语义（可被测试直接断言）：
/// - 成功：含 `compressed_count` / `kept_count`，且含"已压缩"；
/// - `history_too_short` / `below_threshold`：含"无需压缩"，**不得**出现"已压缩"；
/// - `Err`：含错误摘要，**不得**出现"已压缩"。
pub fn compact_outcome_message(result: &Result<ManualCompactionOutcome, String>) -> String {
    match result {
        Ok(outcome) if outcome.compacted && outcome.reason == "pruned_tool_results" => format!(
            "已压缩（裁剪 {} 条过长工具输出），保留 {} 条（tokens {} → {}）",
            outcome.compressed_count,
            outcome.kept_count,
            outcome.before_tokens,
            outcome.after_tokens
        ),
        Ok(outcome) if outcome.compacted => format!(
            "已压缩 {} 条消息，保留 {} 条（tokens {} → {}）",
            outcome.compressed_count,
            outcome.kept_count,
            outcome.before_tokens,
            outcome.after_tokens
        ),
        Ok(outcome) => {
            let reason = match outcome.reason.as_str() {
                "history_too_short" => "历史过短，无需压缩",
                "below_threshold" => "上下文未达到压缩阈值，无需压缩",
                "summary_not_smaller" => "摘要体积未小于原文，无需压缩",
                _ => "无需压缩",
            };
            format!("{reason}（保留 {} 条）", outcome.kept_count)
        }
        Err(error) => {
            let summary: String = error.chars().take(200).collect();
            format!("上下文压缩失败: {summary}")
        }
    }
}

/// 从会话最近一条包含有效 `provider_name` 的 trace 记录逆序提取 `(provider_name, provider_model)`。
/// 跳过失败/中断的无 provider 记录，避免错误回落到全局默认 provider。
pub(crate) fn last_session_provider_identity(
    sessions: &Arc<RwLock<SessionStore>>,
    session_id: &str,
) -> Option<(String, Option<String>)> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let snapshot = read_session_snapshot(sessions, trimmed);
    snapshot.turn_trace_history.iter().rev().find_map(|trace| {
        let name = trace
            .provider_name
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())?;
        let model = trace
            .provider_model
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        Some((name.to_string(), model))
    })
}

impl AgentRuntime {
    /// 根据已读取的会话 `(provider_name, provider_model)` 提示解析压缩 provider，
    /// 保留模型默认 `reasoning_effort`（不借道 `title_provider`，也不持嵌套锁）。
    pub(crate) fn resolve_compaction_provider(
        &self,
        provider_hint: Option<&(String, Option<String>)>,
    ) -> ProviderManager {
        match provider_hint {
            Some((name, model)) => {
                self.resolve_provider_preserving_reasoning(Some(name.as_str()), model.as_deref())
            }
            None => self.resolve_provider_preserving_reasoning(None, None),
        }
    }

    /// 兼容/测试入口：按会话 ID 解析压缩 provider。
    #[cfg(test)]
    pub(crate) fn compaction_provider_for_session(
        &self,
        session_id: Option<&str>,
    ) -> ProviderManager {
        let hint = session_id.and_then(|id| last_session_provider_identity(&self.sessions, id));
        self.resolve_compaction_provider(hint.as_ref())
    }

    /// 构建与当前主对话一致的 Prefix-Fork 压缩上下文（`graph_name` + 工具面 + planner skills + `workspace_mode`）。
    pub(crate) fn compaction_prefix_context(
        &self,
        provider: &ProviderManager,
        harness_mode: pony_protocol::harness_mode::HarnessMode,
        workspace_mode: Option<&str>,
    ) -> CompactionPrefixContext {
        let (capability_snapshot, planner_skills) =
            self.resolve_capability_snapshot_and_skills(provider, harness_mode);
        self.compaction_prefix_context_with_snapshot(
            &capability_snapshot,
            &planner_skills,
            harness_mode,
            workspace_mode,
        )
    }

    /// Wave 3：复用本轮已冻结的 `TurnCapabilitySnapshot` 与 `planner_skills` 构造 Prefix-Fork 压缩上下文，
    /// 避免 mid-turn 期间全局 MCP 通道变更导致主对话与压缩分支 KV-Cache 前缀漂移。
    pub(crate) fn compaction_prefix_context_with_snapshot(
        &self,
        capability_snapshot: &crate::agent::capabilities::TurnCapabilitySnapshot,
        planner_skills: &[crate::agent::capability_bridge::SkillDescriptor],
        harness_mode: pony_protocol::harness_mode::HarnessMode,
        workspace_mode: Option<&str>,
    ) -> CompactionPrefixContext {
        CompactionPrefixContext {
            graph_name: self.graph.name().to_string(),
            tools: capability_snapshot.model_tools.clone(),
            planner_skills: planner_skills.to_vec(),
            harness_mode,
            workspace_mode: workspace_mode
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string),
            capability_snapshot: Some(capability_snapshot.clone()),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum CompactionMode {
    /// 先检查阈值；达标后优先 Stage-1 持久化工具剪枝，若压力已回落阈值以下则短路跳过 LLM 摘要。
    CheckThreshold,
    /// 自动压缩（调用方已判定当前目标 provider 达到水位）：优先 Stage-1 持久化工具剪枝，
    /// 若剪枝后压力回落阈值以下则零 LLM 调用短路；否则进入 Stage-2 摘要。
    Auto,
    /// 强制压缩（用户显式 `/compact` 或溢出自救）：必跑 Stage-2 摘要，回写时一并持久化修剪保留尾部的超大工具输出。
    Forced,
}

/// 手动压缩的唯一实现（契约 C-1；控制面 `HostControlPlane::compact_session` 由这里进入）。
///
/// 三段式：短读快照 → 无锁摘要 → 短写回写。控制面只在解析 provider 与前缀上下文时持短读锁，
/// 之后带着 `sessions` 的 `Arc` 直接调用本函数（审查 F2a：网络调用期间零持锁）。
#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
pub(crate) fn compact_session_with_sessions_and_context(
    sessions: &Arc<RwLock<SessionStore>>,
    provider: ProviderManager,
    session_id: &str,
    force: bool,
    prefix_ctx: &CompactionPrefixContext,
) -> Result<ManualCompactionOutcome, String> {
    let mode = if force {
        CompactionMode::Forced
    } else {
        CompactionMode::CheckThreshold
    };
    compact_session_with_retain_override(sessions, provider, session_id, mode, None, prefix_ctx)
}

pub(super) fn compact_session_with_sessions_for_mode(
    sessions: &Arc<RwLock<SessionStore>>,
    provider: ProviderManager,
    session_id: &str,
    mode: CompactionMode,
    prefix_ctx: &CompactionPrefixContext,
) -> Result<ManualCompactionOutcome, String> {
    compact_session_with_retain_override(sessions, provider, session_id, mode, None, prefix_ctx)
}

/// 模型切换场景专用：用旧的更大窗口 `provider` 执行 Stage-2 摘要，同时按新目标 `threshold_provider`
/// 判定 Stage-1 剪枝是否已足以回落到目标窗口阈值以下。
pub(super) fn compact_session_with_sessions_for_mode_and_threshold(
    sessions: &Arc<RwLock<SessionStore>>,
    provider: ProviderManager,
    threshold_provider: Option<&ProviderManager>,
    session_id: &str,
    mode: CompactionMode,
    prefix_ctx: &CompactionPrefixContext,
) -> Result<ManualCompactionOutcome, String> {
    compact_session_with_options(
        sessions,
        provider,
        threshold_provider,
        session_id,
        mode,
        None,
        prefix_ctx,
    )
}

/// 压缩共享实现：支持常规自动/手动压缩（`retain_override = None`）以及溢出自救时的
/// 收紧保留预算（`retain_override = Some(tokens)`）。
pub(super) fn compact_session_with_retain_override(
    sessions: &Arc<RwLock<SessionStore>>,
    provider: ProviderManager,
    session_id: &str,
    mode: CompactionMode,
    retain_override: Option<usize>,
    prefix_ctx: &CompactionPrefixContext,
) -> Result<ManualCompactionOutcome, String> {
    compact_session_with_options(
        sessions,
        provider,
        None,
        session_id,
        mode,
        retain_override,
        prefix_ctx,
    )
}

#[expect(clippy::needless_pass_by_value, reason = "preserves existing signature for callers across runtime")]
fn compact_session_with_options(
    sessions: &Arc<RwLock<SessionStore>>,
    provider: ProviderManager,
    threshold_provider: Option<&ProviderManager>,
    session_id: &str,
    mode: CompactionMode,
    retain_override: Option<usize>,
    prefix_ctx: &CompactionPrefixContext,
) -> Result<ManualCompactionOutcome, String> {
    let mut compact_span = crate::agent::otel::begin_session_compact_span(session_id);
    let result = compact_session_with_options_inner(
        sessions,
        provider,
        threshold_provider,
        session_id,
        mode,
        retain_override,
        prefix_ctx,
    );
    match &result {
        Ok(outcome) if outcome.compacted => {
            compact_span.record_outcome("compacted", Some(outcome.reason.as_str()));
        }
        Ok(outcome) => {
            compact_span.record_outcome("skipped", Some(outcome.reason.as_str()));
        }
        Err(err) => {
            compact_span.record_outcome("failed", Some(err.as_str()));
        }
    }
    result
}

#[expect(clippy::needless_pass_by_value, reason = "preserves existing signature for callers across runtime")]
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
#[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
#[expect(clippy::cast_precision_loss, reason = "指标/费用/进度浮点近似计算可接受 u64/usize 转 f64 精度损失")]
#[expect(clippy::cast_sign_loss, reason = "已由上下文或领域约束保证非负，符号位转换安全")]
fn compact_session_with_options_inner(
    sessions: &Arc<RwLock<SessionStore>>,
    provider: ProviderManager,
    threshold_provider: Option<&ProviderManager>,
    session_id: &str,
    mode: CompactionMode,
    retain_override: Option<usize>,
    prefix_ctx: &CompactionPrefixContext,
) -> Result<ManualCompactionOutcome, String> {
    let config = CompressionConfig::from_env();

    // 1) 短读锁：取**两条记忆载体**（文本历史 + 原生 transcript）的快照后立刻释放。
    let base = read_session_snapshot(sessions, session_id);
    let base_history = base.history.clone();
    let base_transcript = base.provider_native_transcript.clone();
    let before_tokens = estimate_history_tokens(&base_history)
        .max(estimate_native_transcript_tokens(&base_transcript));
    let raw_measured =
        crate::agent::session::last_context_input_tokens(&base).and_then(|tokens| usize::try_from(tokens).ok());
    let effective_threshold_provider = threshold_provider.unwrap_or(&provider);
    let pressure = ContextPressure::from_layers(&base_history, &base_transcript)
        .with_measured_input_tokens(raw_measured);
    let pre_measured_spike = pressure.is_measured_spike();
    if pre_measured_spike {
        runtime_log(format!(
            "compact:measured_usage_spike session={session_id} measured={raw_measured:?} layered={} plausible_upper={}",
            pressure.layered_tokens(),
            pressure.plausible_measured_upper(),
        ));
    }

    // 2) 非强制模式下未达水位：不改写历史，且**零 LLM 调用**。
    if matches!(mode, CompactionMode::CheckThreshold)
        && !should_compress_pressure(pressure, effective_threshold_provider, &config)
    {
        return Ok(ManualCompactionOutcome::untouched(
            "below_threshold",
            before_tokens,
            base_history.len(),
        ));
    }

    // 2.5) Stage-1 持久化 ToolResultPruner（覆盖全表面，仅保护最近 N 条工具输出）：
    //      在 Auto / CheckThreshold 模式下，若仅靠持久化剪枝即可把压力降回目标阈值以下，
    //      直接落盘并短路跳过 Stage-2 LLM 摘要（零 LLM 成本、零语义损失）。
    if matches!(mode, CompactionMode::CheckThreshold | CompactionMode::Auto)
        && retain_override.is_none()
        && !base_transcript.is_empty()
    {
        let sanitized_measured = (!pre_measured_spike).then_some(raw_measured).flatten();
        if let Some(short_circuited) = try_stage1_persistent_prune_short_circuit(
            sessions,
            effective_threshold_provider,
            session_id,
            &base_history,
            &base_transcript,
            sanitized_measured,
            before_tokens,
            &config,
        )? {
            return Ok(short_circuited);
        }
    }

    // 3) 按 **token 预算**（同时计入 `provider_native_transcript` 体积）切分；没有可压缩区间时
    //    同样不改写历史（也**零 LLM 调用**）。provider 未声明窗口时退回「当前体积 × retain_ratio」。
    let retain_tokens = retain_override.unwrap_or_else(|| {
        retain_tokens_for(effective_threshold_provider, &config)
            .unwrap_or((before_tokens as f64 * config.retain_ratio) as usize)
    });
    let (to_compress, to_keep) =
        split_history_with_transcript(&base_history, &base_transcript, retain_tokens);
    if to_compress.is_empty() {
        return Ok(ManualCompactionOutcome::untouched(
            "history_too_short",
            before_tokens,
            to_keep.len(),
        ));
    }

    // 4) True Prefix-Fork 摘要请求：默认保持前缀原样以命中 KV Cache，仅在请求超出安全窗口时回退剪枝。
    let keep_turns_preview = count_retained_user_turns(&to_keep);
    let raw_compressible_native =
        compressible_native_transcript(&base_transcript, keep_turns_preview);
    let pre_tokens = if raw_compressible_native.is_empty() {
        estimate_history_tokens(&to_compress)
    } else {
        estimate_native_transcript_tokens(&raw_compressible_native)
    };
    let sanitized_measured = (!pre_measured_spike)
        .then(|| measured_input_for_provider(&base, &provider))
        .flatten();
    let (summary_text, pruned_for_overflow) = run_prefix_fork_summarization(
        session_id,
        &provider,
        &base,
        &to_compress,
        &raw_compressible_native,
        prefix_ctx,
        sanitized_measured,
    )?;
    let mut summary_message = wrap_summary_to_message(&summary_text);
    // F3：空摘要（空串/仅空白/仅有 `<session_summary></session_summary>` 壳）一律中止，
    // 不得用空摘要替换历史，也不得报成功。
    if summary_body(&summary_message.content).is_empty() {
        return Err(format!(
            "{COMPACTION_EMPTY_SUMMARY_ERROR_CODE}: compaction aborted (model returned an empty summary)"
        ));
    }
    append_active_runtime_state_to_summary(session_id, &mut summary_message);
    if !is_compaction_summary_smaller(session_id, &summary_message.content, pre_tokens) {
        return Ok(ManualCompactionOutcome::untouched(
            "summary_not_smaller",
            before_tokens,
            to_keep.len(),
        ));
    }
    // 日志命令要留摘要原文（审计/重放可读），在消息被移入压缩结果前取出。
    let summary_for_log = summary_message.content.clone();

    // 5) 短写锁：回写。压缩期间并发追加的消息必须保留，绝不被覆盖丢失。
    let mut store = sessions.write().unwrap_or_else(|e| {
        tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
        e.into_inner()
    });
    let current = store.snapshot_at_readonly(Some(session_id), None, &[]);
    let appended_history = concurrent_suffix(&base_history, &current.history, "history")?;
    let appended_transcript = concurrent_suffix(
        &base_transcript,
        &current.provider_native_transcript,
        "transcript",
    )?;
    let result = apply_compression_with_transcript(
        base_history,
        &base_transcript,
        summary_message,
        retain_tokens,
    );
    if result.compressed_count == 0 {
        // 防御：切分结果为空时不得谎报已压缩。
        return Ok(ManualCompactionOutcome::untouched(
            "history_too_short",
            before_tokens,
            result.kept_count,
        ));
    }

    let compressed_count = result.compressed_count;
    let retained_user_turns = result.retained_user_turns;
    let kept_count = result.kept_count + appended_history.len();
    let mut new_history = result.history;
    new_history.extend(appended_history);
    // **双写 + 摘要注入**：原生 transcript 按同一轮数裁剪，并在首部写入 `<session_summary>` 消息。
    // `native_tool_flow` 会话只消费 `provider_native_transcript`；若只裁剪前缀而不注入摘要，
    // 压缩后模型将彻底丢失早期上下文。
    let mut new_transcript = compact_native_transcript_with_summary(
        &base_transcript,
        retained_user_turns,
        Some(&summary_for_log),
    );
    prune_retained_tail_transcript(session_id, &mut new_transcript);
    new_transcript.extend(appended_transcript);
    let transcript_after_len = new_transcript.len();
    let after_tokens =
        estimate_history_tokens(&new_history).max(estimate_native_transcript_tokens(&new_transcript));
    store.commit_compaction(Some(session_id), new_history, new_transcript, summary_for_log);
    drop(store);

    runtime_log(format!(
        "compact:session={} compressed={} kept={} before_tokens={} after_tokens={} \
         transcript_before={} transcript_after={} prefix_fork_pruned={}",
        session_id,
        compressed_count,
        kept_count,
        before_tokens,
        after_tokens,
        base_transcript.len(),
        transcript_after_len,
        pruned_for_overflow,
    ));

    Ok(ManualCompactionOutcome {
        compacted: true,
        reason: "compacted".to_string(),
        compressed_count,
        kept_count,
        before_tokens,
        after_tokens,
    })
}

/// Issue #3：在空摘要校验通过后，确定性注入当前会话的活跃运行时状态（活跃后台 job_id、goal、未完成 todos）。
fn append_active_runtime_state_to_summary(session_id: &str, summary_message: &mut TurnHistoryMessage) {
    if let Some(runtime_state) =
        crate::agent::context::render_active_runtime_state_for_compaction(session_id)
    {
        summary_message.content = format!(
            "{}\n\n<active_runtime_state>\n{}\n</active_runtime_state>",
            summary_message.content, runtime_state
        );
    }
}

/// 体积收敛校验：当待压缩文本超过基础阈值（>=512 tokens）时，摘要不得大于等于原文。
fn is_compaction_summary_smaller(session_id: &str, summary_content: &str, pre_tokens: usize) -> bool {
    let summary_tokens = estimate_native_message_tokens(&serde_json::json!({
        "role": "user",
        "content": summary_content,
    }));
    if pre_tokens >= 512 && summary_tokens >= pre_tokens {
        runtime_log(format!(
            "compact:session={session_id} skipped reason=summary_not_smaller \
             pre_tokens={pre_tokens} summary_tokens={summary_tokens}"
        ));
        return false;
    }
    true
}

/// 执行 True Prefix-Fork 摘要请求：优先保持前缀原样以命中 KV Cache，仅在上下文溢出时
/// 在共享总超时预算内回退至剪枝请求重试。
fn run_prefix_fork_summarization(
    session_id: &str,
    provider: &ProviderManager,
    base: &SessionSnapshot,
    to_compress: &[TurnHistoryMessage],
    raw_compressible_native: &[serde_json::Value],
    prefix_ctx: &CompactionPrefixContext,
    sanitized_measured: Option<usize>,
) -> Result<(String, bool), String> {
    let (request, pruned_for_overflow) = build_compaction_request(
        provider,
        base,
        to_compress,
        raw_compressible_native,
        prefix_ctx,
        sanitized_measured,
        PrefixForkPruneMode::VerbatimFirst,
    );
    let compaction_started_at = std::time::Instant::now();
    let total_compaction_deadline = Duration::from_secs(COMPACTION_TIMEOUT_SECS);
    match summarize_with_deadline_budget(
        session_id,
        provider,
        &request,
        prefix_ctx.tools.clone(),
        total_compaction_deadline,
    ) {
        Ok(text) => Ok((text, pruned_for_overflow)),
        Err(err)
            if !pruned_for_overflow
                && !raw_compressible_native.is_empty()
                && is_context_overflow_error(&err) =>
        {
            let remaining = total_compaction_deadline
                .saturating_sub(compaction_started_at.elapsed());
            if remaining < Duration::from_secs(1) {
                return Err(err);
            }
            runtime_log(format!(
                "compact:prefix_fork_overflow_fallback session={session_id} err={err}"
            ));
            let (pruned_req, did_prune) = build_compaction_request(
                provider,
                base,
                to_compress,
                raw_compressible_native,
                prefix_ctx,
                sanitized_measured,
                PrefixForkPruneMode::ForcePrune,
            );
            if !did_prune {
                return Err(err);
            }
            let text = summarize_with_deadline_budget(
                session_id,
                provider,
                &pruned_req,
                prefix_ctx.tools.clone(),
                remaining,
            )?;
            Ok((text, true))
        }
        Err(err) => Err(err),
    }
}

/// Stage-1 持久化工具结果剪枝：覆盖整条 `provider_native_transcript`（仅保护最近 N 条工具输出）。
/// 若剪枝后估算压力回落到阈值以下，则短写锁持久化剪枝结果并短路返回 `Ok(Some(outcome))`（零 LLM 调用）；
/// 否则返回 `Ok(None)`，由调用方继续执行 Stage-2 LLM 摘要。
#[expect(clippy::too_many_arguments, reason = "stage-1 short-circuit needs session store, provider, baseline layers, and threshold config")]
fn try_stage1_persistent_prune_short_circuit(
    sessions: &Arc<RwLock<SessionStore>>,
    threshold_provider: &ProviderManager,
    session_id: &str,
    base_history: &[TurnHistoryMessage],
    base_transcript: &[Value],
    sanitized_measured: Option<usize>,
    before_tokens: usize,
    config: &CompressionConfig,
) -> Result<Option<ManualCompactionOutcome>, String> {
    let before_transcript_tokens = estimate_native_transcript_tokens(base_transcript);
    let mut pruned_transcript = base_transcript.to_vec();
    let prune_outcome = crate::agent::tool_pruner::prune_native_messages_persistent(
        &mut pruned_transcript,
        crate::agent::tool_pruner::DEFAULT_PERSISTENT_PROTECT_TAIL_MESSAGES,
        crate::agent::tool_pruner::PruneBudget::TRANSCRIPT,
    );
    if prune_outcome.pruned_count == 0 {
        return Ok(None);
    }
    let after_transcript_tokens = estimate_native_transcript_tokens(&pruned_transcript);
    let saved_tokens = before_transcript_tokens.saturating_sub(after_transcript_tokens);
    // 已在剪枝前判定并剥离毛刺：此处直接用 `adjusted_measured.max(post_layered)` 对比目标阈值，
    // 既避免剪枝后 `3x` 上界收缩导致合法 `adjusted_measured` 被误杀为毛刺，也避免毛刺减去
    // `saved_tokens` 后反向跌入合法区间导致假阳性。
    let adjusted_measured = sanitized_measured.map(|m| m.saturating_sub(saved_tokens));
    let post_layered = ContextPressure::from_layers(base_history, &pruned_transcript).layered_tokens();
    let post_effective = adjusted_measured.unwrap_or(0).max(post_layered);
    let still_over_threshold =
        crate::agent::compression::compression_threshold_tokens(threshold_provider, config)
            .is_some_and(|threshold| post_effective > threshold);
    if still_over_threshold {
        return Ok(None);
    }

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
    let mut new_history = base_history.to_vec();
    new_history.extend(appended_history);
    pruned_transcript.extend(appended_transcript);
    let after_tokens = estimate_history_tokens(&new_history)
        .max(estimate_native_transcript_tokens(&pruned_transcript));
    let kept_count = new_history.len();
    // 传空摘要：仅持久化裁剪后的 native transcript，不改写对话历史也不写入 HistorySquash 事件。
    store.commit_compaction(Some(session_id), new_history, pruned_transcript, String::new());
    drop(store);

    runtime_log(format!(
        "compact:stage1_pruner_short_circuit session={session_id} pruned={} chars_saved={} before_tokens={before_tokens} after_tokens={after_tokens}",
        prune_outcome.pruned_count, prune_outcome.chars_saved,
    ));
    Ok(Some(ManualCompactionOutcome {
        compacted: true,
        reason: "pruned_tool_results".to_string(),
        compressed_count: prune_outcome.pruned_count,
        kept_count,
        before_tokens,
        after_tokens,
    }))
}

fn prune_retained_tail_transcript(session_id: &str, transcript: &mut [Value]) {
    let tail_prune = crate::agent::tool_pruner::prune_native_messages_persistent(
        transcript,
        crate::agent::tool_pruner::DEFAULT_PERSISTENT_PROTECT_TAIL_MESSAGES,
        crate::agent::tool_pruner::PruneBudget::TRANSCRIPT,
    );
    if tail_prune.pruned_count > 0 {
        runtime_log(format!(
            "compact:stage2_retained_tail_pruned session={session_id} pruned={} chars_saved={}",
            tail_prune.pruned_count, tail_prune.chars_saved
        ));
    }
}

/// 读取会话快照（短读锁，锁毒化按既有惯例恢复）。
///
/// 返回整份快照而不是只返回 `history`：压缩必须同时判定/裁剪 `provider_native_transcript`
/// 与读取上一请求的真实 input token，三者都只在快照上才拿得到。
pub(super) fn read_session_snapshot(
    sessions: &Arc<RwLock<SessionStore>>,
    session_id: &str,
) -> crate::agent::session::SessionSnapshot {
    let store = sessions.read().unwrap_or_else(|e| {
        tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
        e.into_inner()
    });
    store.snapshot_at_readonly(Some(session_id), None, &[])
}

/// 计算压缩请求的安全 `max_output_tokens`：
/// - 若模型配置了 `reasoning_budget_tokens`（如 Anthropic Thinking），必须严格满足
///   `max_tokens > reasoning_budget_tokens`（避免上游 400），同时不超过 `provider.max_output_tokens()`
///   （除非模型自身 `max_output_tokens <= budget`，此时至少抬升至 `budget + 1`）；
/// - 否则取 `COMPACTION_MAX_OUTPUT_TOKENS` 与模型上限的较小值（至少 1）；
/// - `provider.max_output_tokens() == 0`（哨兵：不设上限）视为未声明上限，取 desired。
fn compaction_max_output_tokens(provider: &ProviderManager) -> u32 {
    let provider_cap = provider.max_output_tokens();
    let cap = |desired: u32| {
        if provider_cap == 0 {
            desired
        } else {
            desired.min(provider_cap.max(1))
        }
    };
    if let Some(budget) = provider.reasoning_budget_tokens() {
        let min_valid = budget.saturating_add(1);
        let desired = budget.saturating_add(COMPACTION_MAX_OUTPUT_TOKENS);
        cap(desired).max(min_valid)
    } else {
        cap(COMPACTION_MAX_OUTPUT_TOKENS)
    }
}

/// 估算随 Prefix-Fork 请求下发的工具定义 schema token 开销（与文本 token 估算口径对齐）。
fn estimate_tools_tokens(tools: &[ToolDefinition]) -> usize {
    if tools.is_empty() {
        return 0;
    }
    let total_chars: usize = tools
        .iter()
        .map(|tool| {
            tool.name.len()
                + tool.description.len()
                + tool.input_schema.to_string().len()
                + 32
        })
        .sum();
    (total_chars / 3).max(1)
}

/// 计算安全 Prefix-Fork 摘要输入预算：为摘要输出预留 `max_output_tokens`，并设 95% 窗口上限。
fn prefix_fork_safe_input_budget(
    provider: &ProviderManager,
    max_output_tokens: u32,
) -> Option<usize> {
    let window = usize::try_from(provider.context_window_tokens()?).unwrap_or(usize::MAX);
    let reserve_output = usize::try_from(max_output_tokens).unwrap_or(usize::MAX);
    let ninety_five_pct = window.saturating_mul(95) / 100;
    Some(ninety_five_pct.min(window.saturating_sub(reserve_output)))
}

/// 准备 Prefix-Fork 原生消息片段：
/// - 默认保持前缀**原样不修改**（仅在存在未闭合/孤儿工具往返时做协议闭合），以最大化 KV Cache 命中率；
/// - 若有经过毛刺防护的上轮真实 `sanitized_measured_input_tokens`，优先以「真实输入 + 压缩指令」对照安全预算，
///   避免本地 `chars/3` 启发式高估导致在摘要前误触发 `prune_native_messages_in_place` 破坏 500K+ KV Cache 前缀；
/// - 仅在 `matches!(prune_mode, PrefixForkPruneMode::ForcePrune) == true`（真实溢出回退）或确已超出安全预算时才回退执行就地剪枝；
/// - 返回 `(prepared_native, pruned_for_overflow)`，其中 `pruned_for_overflow` 仅在剪枝实际改写内容时为 `true`。
#[expect(clippy::too_many_arguments, reason = "prefix-fork slice preparation needs provider, prefix, transcript, prompt, tools, measured usage, and matches!(prune_mode, PrefixForkPruneMode::ForcePrune) flag")]
fn prepare_prefix_fork_native_slice(
    provider: &ProviderManager,
    stable_native_prefix: &[Value],
    raw_compressible_native: &[Value],
    compaction_prompt: &str,
    tools: &[ToolDefinition],
    max_output_tokens: u32,
    sanitized_measured_input_tokens: Option<usize>,
    prune_mode: PrefixForkPruneMode,
) -> (Vec<Value>, bool) {
    if raw_compressible_native.is_empty() {
        return (Vec::new(), false);
    }
    let (repaired, _) =
        crate::agent::tool_pruner::repair_and_filter_tool_roundtrips(raw_compressible_native);
    if !matches!(prune_mode, PrefixForkPruneMode::ForcePrune) {
        let Some(safe_budget) = prefix_fork_safe_input_budget(provider, max_output_tokens) else {
            return (repaired, false);
        };
        let prompt_tokens = estimate_native_message_tokens(&serde_json::json!({
            "role": "user",
            "content": compaction_prompt,
        }));
        let total_tokens = estimate_native_transcript_tokens(stable_native_prefix)
            .saturating_add(estimate_native_transcript_tokens(&repaired))
            .saturating_add(prompt_tokens)
            .saturating_add(estimate_tools_tokens(tools));
        if total_tokens <= safe_budget {
            return (repaired, false);
        }
        // 当存在同 provider/model 的真实上轮输入计数时：若 `measured + prompt <= safe_budget`
        // 且本地估算未大幅甩开 `measured`（排除测后新追加巨量工具输出），则保持前缀原样以保 KV Cache。
        if let Some(measured) = sanitized_measured_input_tokens {
            let post_measurement_growth_guard = measured
                .saturating_mul(2)
                .saturating_add(16_384);
            if measured.saturating_add(prompt_tokens) <= safe_budget
                && total_tokens <= post_measurement_growth_guard
            {
                return (repaired, false);
            }
        }
    }
    let before_prune = repaired.clone();
    let mut pruned = repaired;
    crate::agent::tool_pruner::prune_native_messages_in_place(&mut pruned);
    let actually_pruned = pruned != before_prune;
    let (repaired_pruned, _) =
        crate::agent::tool_pruner::repair_and_filter_tool_roundtrips(&pruned);
    (repaired_pruned, actually_pruned)
}

/// 构建 True Prefix-Fork 摘要请求：
/// - 若存在原生 transcript，在 `native_messages` 中复用与主对话一致的稳定系统前缀 + 未修改的真实
///   `user`/`assistant`/`tool` 往返（仅超窗或溢出回退时剪枝），并在尾部以 `user` 消息追加压缩指令以复用 KV Cache；
/// - 同步基于实际下发段构建精确的 `ProviderRequestObservation`（含动态工具面标记）；
/// - 采样温度与输出上限均与 `provider` 配置对齐，避免破坏缓存键或触发 Anthropic thinking 400。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrefixForkPruneMode {
    VerbatimFirst,
    ForcePrune,
}

fn build_compaction_request(
    provider: &ProviderManager,
    session: &crate::agent::session::SessionSnapshot,
    to_compress: &[TurnHistoryMessage],
    raw_compressible_native: &[Value],
    prefix_ctx: &CompactionPrefixContext,
    sanitized_measured_input_tokens: Option<usize>,
    prune_mode: PrefixForkPruneMode,
) -> (ProviderRequest, bool) {
    let compaction_prompt = build_compression_system_prompt();
    let max_output_tokens = compaction_max_output_tokens(provider);
    let (stable_input_prefix, stable_native_prefix, stable_prefix_text, semi_stable_prefix_text) =
        crate::agent::context::stable_compaction_prefix_with_snapshot(
            &prefix_ctx.graph_name,
            provider,
            session,
            prefix_ctx.harness_mode,
            &prefix_ctx.planner_skills,
            prefix_ctx.workspace_mode.as_deref(),
            prefix_ctx.capability_snapshot.as_ref(),
        );

    let mut input_messages = Vec::with_capacity(stable_input_prefix.len() + to_compress.len() + 1);
    input_messages.extend(stable_input_prefix);
    for message in to_compress {
        if message.role == "assistant" {
            input_messages.push(ProviderMessage::developer(format!(
                "Previous assistant reply: {}",
                message.content
            )));
        } else {
            input_messages.push(ProviderMessage::user(&message.content));
        }
    }
    input_messages.push(ProviderMessage::user(compaction_prompt.clone()));

    let (native_messages, pruned_for_overflow, body_observation_text) =
        if raw_compressible_native.is_empty()
            || !provider.supports_native_tool_transcript_replay()
        {
            let text_body = to_compress
                .iter()
                .map(|m| format!("{}:{}", m.role, m.content))
                .collect::<Vec<_>>()
                .join("
");
            (Vec::new(), false, text_body)
        } else {
            let (prepared_native, pruned) = prepare_prefix_fork_native_slice(
                provider,
                &stable_native_prefix,
                raw_compressible_native,
                &compaction_prompt,
                &prefix_ctx.tools,
                max_output_tokens,
                sanitized_measured_input_tokens,
                prune_mode,
            );
            let native_body = prepared_native
                .iter()
                .filter_map(|v| serde_json::to_string(v).ok())
                .collect::<Vec<_>>()
                .join("
");
            let mut native = Vec::with_capacity(
                stable_native_prefix.len() + prepared_native.len() + 1,
            );
            native.extend(stable_native_prefix);
            native.extend(prepared_native);
            native.push(serde_json::json!({
                "role": "user",
                "content": compaction_prompt,
            }));
            (native, pruned, native_body)
        };

    let semi_stable_context_text = match (
        semi_stable_prefix_text.is_empty(),
        body_observation_text.is_empty(),
    ) {
        (true, true) => String::new(),
        (true, false) => body_observation_text,
        (false, true) => semi_stable_prefix_text,
        (false, false) => format!("{semi_stable_prefix_text}
{body_observation_text}"),
    };
    let mut observation = crate::agent::provider::ProviderRequestObservation {
        stable_prefix_text,
        semi_stable_context_text,
        volatile_input_text: compaction_prompt,
        prompt_cache_key: pony_protocol::provider_types::derive_prompt_cache_key(
            &session.conversation_id,
        ),
        ..Default::default()
    };
    let is_dynamic_surface = prefix_ctx
        .capability_snapshot
        .as_ref()
        .map_or_else(
            || {
                !prefix_ctx.harness_mode.is_minimal()
                    && crate::agent::mcp_config::tool_surface_is_dynamic()
            },
            |snap| snap.tool_surface_is_dynamic,
        );
    observation.note_dynamic_tool_surface(is_dynamic_surface);

    (
        ProviderRequest {
            model: provider.model().to_string(),
            input: input_messages,
            images: Vec::new(),
            native_messages,
            observation,
            temperature: provider.temperature(),
            max_output_tokens,
        },
        pruned_for_overflow,
    )
}

type CompactionWorkerPayload = (
    Result<crate::agent::provider::ProviderDecision, String>,
    Option<u64>,
    Option<std::time::SystemTime>,
);

fn summarize_attempt_with_deadline(
    session_id: &str,
    provider: &ProviderManager,
    request: &ProviderRequest,
    tools: Vec<ToolDefinition>,
    deadline: Duration,
) -> Result<crate::agent::provider::ProviderDecision, String> {
    let streamable = provider.supports_true_streaming_decision();
    let transport = if streamable {
        crate::agent::otel::LLM_REQUEST_TRANSPORT_STREAM
    } else {
        crate::agent::otel::LLM_REQUEST_TRANSPORT_BUFFERED
    };
    let mut llm_span = crate::agent::turn_flow_otel::start_llm_span_for_request(
        provider,
        request,
        crate::agent::turn_flow::LlmRequestMode::Compaction,
        transport,
        None,
    );
    llm_span.record_session_id_fallback(session_id);
    let started_at = std::time::Instant::now();

    let (tx, rx) = mpsc::channel::<CompactionWorkerPayload>();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_for_worker = Arc::clone(&cancel);
    let provider_for_worker = provider.clone();
    let request_for_worker = request.clone();

    std::thread::spawn(move || {
        let _guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
        let mut first_token_time: Option<std::time::Instant> = None;
        let mut first_token_wall_time: Option<std::time::SystemTime> = None;
        let result = if streamable {
            let cancel_check = || cancel_for_worker.load(AtomicOrdering::Relaxed);
            let stream_guard = ProviderStreamGuard::new(
                deadline,
                ProviderStreamGuard::DEFAULT_CANCEL_TICK,
                Some(&cancel_check),
            );
            provider_for_worker.decide_with_tools_stream_bounded(
                &stream_guard,
                &request_for_worker,
                &tools,
                |_chunk| {
                    if first_token_time.is_none() {
                        first_token_time = Some(std::time::Instant::now());
                        first_token_wall_time = Some(std::time::SystemTime::now());
                    }
                },
            )
        } else {
            provider_for_worker.decide_with_tools(&request_for_worker, &tools)
        };
        let ttft_ms = first_token_time.map(|t| u64::try_from(t.duration_since(started_at).as_millis()).unwrap_or(u64::MAX));
        // 接收端可能已因超时返回：发送失败是可接受的（结果已无人等待）。
        let _ = tx.send((result, ttft_ms, first_token_wall_time));
    });

    let (decision_result, ttft_ms, first_token_wall_time) = match rx.recv_timeout(deadline) {
        Ok(payload) => payload,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // 协作取消：流式 provider 在下一次帧/守卫检查点退出。
            cancel.store(true, AtomicOrdering::Relaxed);
            (
                Err(format!(
                    "{COMPACTION_TIMEOUT_ERROR_CODE}: manual compaction summarization timed out after {}s",
                    deadline.as_secs()
                )),
                None,
                None,
            )
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => (
            Err("compaction: summarization worker exited without a result".to_string()),
            None,
            None,
        ),
    };
    let elapsed_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    // 压缩调用的错误不向父 `agent.turn` 传播，避免尽力而为的预压失败污染正常完成的主 turn。
    crate::agent::turn_flow_otel::finish_llm_span_decision_with_propagation(
        &mut llm_span,
        provider,
        request,
        &decision_result,
        elapsed_ms,
        ttft_ms,
        first_token_wall_time,
        crate::agent::turn_flow_otel::TurnErrorPropagation::LocalOnly,
    );
    decision_result
}

fn unexpected_tool_call_names(decision: &crate::agent::provider::ProviderDecision) -> Vec<String> {
    let mut names: Vec<String> = decision
        .tool_calls
        .iter()
        .map(|call| call.name.clone())
        .collect();
    if names.is_empty() {
        if let Some(call) = decision.tool_call.as_ref() {
            names.push(call.name.clone());
        }
    }
    names
}

/// 带**确定性墙钟上界**、**统一 OTel / Langfuse 观测**与**意外工具调用兜底**的摘要调用（审查 F2b）。
///
/// - 首次请求传入与主对话一致的 `tools` 数组维持 Prefix-Fork KV Cache；
/// - 若模型在 `tool_choice: "auto"` 下仍输出工具调用（含「前言文本 + tool_call」），绝不把前言当作摘要写入历史，
///   而是记录告警并在剩余预算内以空工具表 `&[]` 自动重试一次，确保不静默丢历史。
fn is_context_overflow_error(err: &str) -> bool {
    matches!(
        pony_provider::retry::ProviderRetryPolicy::new(
            pony_provider::retry::BackoffConfig::default()
        )
        .classify(err),
        pony_provider::retry::FailureKind::RequiresRequestMutation { .. }
    )
}

/// 仅当最近一次已结算的 turn trace 与当前压缩 `provider`/`model` 匹配时才采信其 `context_input_tokens`，
/// 避免跨模型切换后将旧模型的 token 计数误用于新模型预算判定。
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
#[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
fn measured_input_for_provider(
    snapshot: &crate::agent::session::SessionSnapshot,
    provider: &ProviderManager,
) -> Option<usize> {
    let measured = crate::agent::session::last_context_input_tokens(snapshot)? as usize;
    let invalidated_turn_id = snapshot.last_compacted_trace_turn_id.as_deref();
    let trace = snapshot
        .turn_trace_history
        .iter()
        .rev()
        .take_while(|t| invalidated_turn_id != Some(t.turn_id.as_str()))
        .find(|t| {
            t.provider_call_records
                .last()
                .and_then(|c| c.input_tokens)
                .or(t.context_input_tokens)
                .or(t.input_tokens)
                .is_some_and(|tokens| tokens > 0)
        })?;
    let trace_provider = trace.provider_name.as_deref()?;
    let trace_model = trace.provider_model.as_deref()?;
    if trace_provider == provider.name() && trace_model == provider.model() {
        Some(measured)
    } else {
        None
    }
}

#[cfg(test)]
fn summarize_with_deadline(
    session_id: &str,
    provider: &ProviderManager,
    request: &ProviderRequest,
    tools: Vec<ToolDefinition>,
) -> Result<String, String> {
    summarize_with_deadline_budget(
        session_id,
        provider,
        request,
        tools,
        Duration::from_secs(COMPACTION_TIMEOUT_SECS),
    )
}

fn summarize_with_deadline_budget(
    session_id: &str,
    provider: &ProviderManager,
    request: &ProviderRequest,
    tools: Vec<ToolDefinition>,
    total_deadline: Duration,
) -> Result<String, String> {
    let overall_start = std::time::Instant::now();
    let had_tools = !tools.is_empty();
    let first =
        summarize_attempt_with_deadline(session_id, provider, request, tools, total_deadline)?;
    let tool_names = unexpected_tool_call_names(&first);
    if tool_names.is_empty() {
        return Ok(first.output_text);
    }

    tracing::warn!(
        target: "pony_agent::compaction",
        session_id,
        attempted_tools = ?tool_names,
        has_preamble_text = !first.output_text.trim().is_empty(),
        "compaction model emitted unexpected tool call under prefix-fork; retrying without tools"
    );
    if had_tools {
        let remaining = total_deadline.saturating_sub(overall_start.elapsed());
        if remaining >= Duration::from_secs(1) {
            let retry = summarize_attempt_with_deadline(
                session_id,
                provider,
                request,
                Vec::new(),
                remaining,
            )?;
            let retry_tools = unexpected_tool_call_names(&retry);
            if retry_tools.is_empty() {
                return Ok(retry.output_text);
            }
            return Err(format!(
                "{COMPACTION_UNEXPECTED_TOOL_CALL_ERROR_CODE}: compaction retry still emitted tool call(s): {}",
                retry_tools.join(", ")
            ));
        }
    }
    Err(format!(
        "{COMPACTION_UNEXPECTED_TOOL_CALL_ERROR_CODE}: compaction model emitted tool call(s) instead of summary: {}",
        tool_names.join(", ")
    ))
}

/// 取出「wrap 后的摘要消息」里属于模型输出的正文（剥掉固定前后缀）。
///
/// 用于 F3 判定：模型只回一个 `<session_summary></session_summary>` 壳时，wrap 后的消息
/// 仍然非空（前后缀在里面），但**实质摘要为空**，不得据此改写历史。
fn summary_body(wrapped_content: &str) -> String {
    let prefix = build_summary_prefix();
    let suffix = build_summary_suffix();
    let trimmed = wrapped_content.trim();
    let without_prefix = trimmed.strip_prefix(prefix.trim()).unwrap_or(trimmed);
    let body = without_prefix
        .strip_suffix(suffix.trim())
        .unwrap_or(without_prefix);
    body.trim().to_string()
}

/// 压缩期间被并发追加的消息（历史快照基线之后新增的部分）。
///
/// - 基线未被改写（`current` 与 `base` 逐条相等）⇒ 返回新增尾部，回写时原样保留；
/// - 基线被改写（分支切换 / 清空 / 重写）⇒ 返回 `Err`，放弃写入而不是覆盖丢数据。
pub(super) fn concurrent_suffix<T: PartialEq + Clone>(
    base: &[T],
    current: &[T],
    label: &str,
) -> Result<Vec<T>, String> {
    if current.len() < base.len() {
        return Err(format!(
            "{COMPACTION_HISTORY_CHANGED_ERROR_CODE}: session {label} shrank during compaction; \
             refusing to overwrite (base={}, current={})",
            base.len(),
            current.len()
        ));
    }
    if current[..base.len()] != *base {
        return Err(format!(
            "{COMPACTION_HISTORY_CHANGED_ERROR_CODE}: session {label} was rewritten during \
             compaction; refusing to overwrite {} entries",
            current.len()
        ));
    }
    Ok(current[base.len()..].to_vec())
}

#[cfg(test)]
#[path = "compaction_ops_tests.rs"]
mod tests;
