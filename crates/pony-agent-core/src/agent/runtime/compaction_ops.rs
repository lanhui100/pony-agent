// compaction_ops: 手动上下文压缩（斜杠命令 /compact 的 Rust 核心实现）。
//
// 复用 `agent/compression.rs` 的纯数据变换；本模块只负责编排与 IO 纪律：
// - **锁纪律**（契约 C-1 语义 1 / 审查 F2a）：网络调用期间**不持有** `sessions` 读写锁，
//   控制面也不得在持有 `runtime` 读锁时发起调用 ⇒ 流程拆成「短读快照 → 无锁摘要 → 短写回写」。
// - **时长上界**（审查 F2b）：摘要调用在独立线程执行，调用方以**墙钟 deadline** 兜底
//   （半开连接也会按时返回 Err，TUI 不会永久卡在「正在压缩上下文…」）；真流式 provider
//   同时把同一 deadline 接进 `ProviderStreamGuard`，可协作取消。
// - **空摘要**（审查 F3）：摘要为空/仅空白一律 `Err`，绝不用空摘要替换历史报成功。
use super::*;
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
pub const COMPACTION_TIMEOUT_SECS: u64 = 60;

/// 超时错误码（调用方可按前缀辨识；不是静默截断，也不谎报成功）。
pub const COMPACTION_TIMEOUT_ERROR_CODE: &str = "compaction_deadline_exceeded";

/// 空摘要错误码（审查 F3：摘要为空 ⇒ 中止，不得改写历史）。
pub const COMPACTION_EMPTY_SUMMARY_ERROR_CODE: &str = "empty_summary";

/// 历史在压缩期间被并发改写（非同源追加）时的错误码：放弃写入而不是覆盖丢数据。
pub const COMPACTION_HISTORY_CHANGED_ERROR_CODE: &str = "compaction_history_changed";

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

impl AgentRuntime {
    /// 手动压缩用的 provider（解析策略与生产 turn 一致：默认 provider selection）。
    ///
    /// 单独抽出是为了让控制面只在**解析 provider 期间**持 `runtime` 读锁（毫秒级），
    /// 不再把读锁跨到网络调用上（审查 F2a）。
    pub(crate) fn compaction_provider(&self) -> ProviderManager {
        self.title_provider(None, None)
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
/// 三段式：短读快照 → 无锁摘要 → 短写回写。控制面只在解析 provider 时持 `runtime` 读锁，
/// 之后带着 `sessions` 的 `Arc` 直接调用本函数（审查 F2a：网络调用期间零持锁）。
pub(crate) fn compact_session_with_sessions(
    sessions: &Arc<RwLock<SessionStore>>,
    provider: ProviderManager,
    session_id: &str,
    force: bool,
) -> Result<ManualCompactionOutcome, String> {
    let mode = if force {
        CompactionMode::Forced
    } else {
        CompactionMode::CheckThreshold
    };
    compact_session_with_retain_override(
        sessions,
        provider,
        session_id,
        mode,
        None,
        crate::agent::minimal_mode::resolve_session_harness_mode(session_id),
    )
}

pub(super) fn compact_session_with_sessions_for_mode(
    sessions: &Arc<RwLock<SessionStore>>,
    provider: ProviderManager,
    session_id: &str,
    mode: CompactionMode,
    harness_mode: pony_protocol::harness_mode::HarnessMode,
) -> Result<ManualCompactionOutcome, String> {
    compact_session_with_retain_override(sessions, provider, session_id, mode, None, harness_mode)
}

/// 模型切换场景专用：用旧的更大窗口 `provider` 执行 Stage-2 摘要，同时按新目标 `threshold_provider`
/// 判定 Stage-1 剪枝是否已足以回落到目标窗口阈值以下。
pub(super) fn compact_session_with_sessions_for_mode_and_threshold(
    sessions: &Arc<RwLock<SessionStore>>,
    provider: ProviderManager,
    threshold_provider: Option<&ProviderManager>,
    session_id: &str,
    mode: CompactionMode,
    harness_mode: pony_protocol::harness_mode::HarnessMode,
) -> Result<ManualCompactionOutcome, String> {
    compact_session_with_options(
        sessions,
        provider,
        threshold_provider,
        session_id,
        mode,
        None,
        harness_mode,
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
    harness_mode: pony_protocol::harness_mode::HarnessMode,
) -> Result<ManualCompactionOutcome, String> {
    compact_session_with_options(
        sessions,
        provider,
        None,
        session_id,
        mode,
        retain_override,
        harness_mode,
    )
}

fn compact_session_with_options(
    sessions: &Arc<RwLock<SessionStore>>,
    provider: ProviderManager,
    threshold_provider: Option<&ProviderManager>,
    session_id: &str,
    mode: CompactionMode,
    retain_override: Option<usize>,
    harness_mode: pony_protocol::harness_mode::HarnessMode,
) -> Result<ManualCompactionOutcome, String> {
    let config = CompressionConfig::default();

    // 1) 短读锁：取**两条记忆载体**（文本历史 + 原生 transcript）的快照后立刻释放。
    let base = read_session_snapshot(sessions, session_id);
    let base_history = base.history.clone();
    let base_transcript = base.provider_native_transcript.clone();
    let before_tokens = estimate_history_tokens(&base_history)
        .max(estimate_native_transcript_tokens(&base_transcript));
    let raw_measured =
        crate::agent::session::last_context_input_tokens(&base).map(|tokens| tokens as usize);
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
            .unwrap_or_else(|| (before_tokens as f64 * config.retain_ratio) as usize)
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

    // 4) 摘要前置 Pruner + Prefix-Fork 摘要请求（复用对话前缀，保留真实角色与工具往返）。
    let keep_turns_preview = count_retained_user_turns(&to_keep);
    let mut compressible_native =
        compressible_native_transcript(&base_transcript, keep_turns_preview);
    if !compressible_native.is_empty() {
        crate::agent::tool_pruner::prune_native_messages_in_place(&mut compressible_native);
        compressible_native =
            crate::agent::tool_pruner::repair_and_filter_tool_roundtrips(&compressible_native).0;
    }
    let pre_tokens = if compressible_native.is_empty() {
        estimate_history_tokens(&to_compress)
    } else {
        estimate_native_transcript_tokens(&compressible_native)
    };
    let request = build_compaction_request(
        &provider,
        &base,
        &to_compress,
        &compressible_native,
        harness_mode,
    );
    let summary_text = summarize_with_deadline(provider, request)?;
    let summary_message = wrap_summary_to_message(&summary_text);
    // F3：空摘要（空串/仅空白/仅有 `<session_summary></session_summary>` 壳）一律中止，
    // 不得用空摘要替换历史，也不得报成功。
    if summary_body(&summary_message.content).is_empty() {
        return Err(format!(
            "{COMPACTION_EMPTY_SUMMARY_ERROR_CODE}: compaction aborted (model returned an empty summary)"
        ));
    }
    // 体积收敛校验：当待压缩文本超过基础阈值（>=512 tokens）时，摘要不得大于等于原文。
    let summary_tokens = estimate_native_message_tokens(&serde_json::json!({
        "role": "user",
        "content": summary_message.content.as_str(),
    }));
    if pre_tokens >= 512 && summary_tokens >= pre_tokens {
        runtime_log(format!(
            "compact:session={session_id} skipped reason=summary_not_smaller \
             pre_tokens={pre_tokens} summary_tokens={summary_tokens}"
        ));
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
         transcript_before={} transcript_after={}",
        session_id,
        compressed_count,
        kept_count,
        before_tokens,
        after_tokens,
        base_transcript.len(),
        transcript_after_len,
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

/// 构建 Prefix-Fork 摘要请求：
/// - 若存在原生 transcript（且已先经过 ToolResultPruner 修剪与配对修复），在 `native_messages` 中复用
///   稳定系统前缀 + 真实 `user`/`assistant`/`tool` 往返，并在尾部以 `user` 消息追加压缩指令以复用 KV Cache；
/// - 非原生路径在 `input` 中保留 `user` 与 `Previous assistant reply:` 角色区分（不再混为纯 `user`）。
fn build_compaction_request(
    provider: &ProviderManager,
    session: &crate::agent::session::SessionSnapshot,
    to_compress: &[TurnHistoryMessage],
    compressible_native: &[Value],
    harness_mode: pony_protocol::harness_mode::HarnessMode,
) -> ProviderRequest {
    let compaction_prompt = build_compression_system_prompt();
    let (stable_input_prefix, stable_native_prefix) =
        crate::agent::context::stable_compaction_prefix("coding", provider, session, harness_mode);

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

    let native_messages = if compressible_native.is_empty()
        || !provider.supports_native_tool_transcript_replay()
    {
        Vec::new()
    } else {
        let mut native = Vec::with_capacity(
            stable_native_prefix.len() + compressible_native.len() + 1,
        );
        native.extend(stable_native_prefix);
        native.extend_from_slice(compressible_native);
        native.push(serde_json::json!({
            "role": "user",
            "content": compaction_prompt,
        }));
        native
    };

    ProviderRequest {
        model: provider.model().to_string(),
        input: input_messages,
        images: Vec::new(),
        native_messages,
        observation: ProviderRequestObservation::default(),
        temperature: 0.3,
        max_output_tokens: 2048,
    }
}

/// 带**确定性墙钟上界**的摘要调用（审查 F2b）。
///
/// 为什么需要外层 deadline：`ProviderStreamGuard` 的 deadline 只在收到帧时检查，半开连接下
/// 永不触发（只能等 provider 的 180s 读空闲预算）；因此把调用放进 worker 线程，由调用方
/// `recv_timeout` 兜底。真流式 provider 同时接入同一 deadline + 取消位，超时后能协作退出；
/// 非流式 provider（含 anthropic 同步路径）由外层 deadline 兜底。
fn summarize_with_deadline(
    provider: ProviderManager,
    request: ProviderRequest,
) -> Result<String, String> {
    let deadline = Duration::from_secs(COMPACTION_TIMEOUT_SECS);
    let (tx, rx) = mpsc::channel::<Result<String, String>>();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_for_worker = Arc::clone(&cancel);
    let streamable = provider.supports_true_streaming_decision();

    std::thread::spawn(move || {
        let _guard = crate::agent::runtime_helper::TestRuntimeGuard::new();
        let result = if streamable {
            let cancel_check = || cancel_for_worker.load(AtomicOrdering::Relaxed);
            let stream_guard = ProviderStreamGuard::new(
                deadline,
                ProviderStreamGuard::DEFAULT_CANCEL_TICK,
                Some(&cancel_check),
            );
            provider
                .decide_with_tools_stream_bounded(&stream_guard, &request, &[], |_chunk| {})
                .map(|decision| decision.output_text)
        } else {
            provider
                .decide_with_tools(&request, &[])
                .map(|decision| decision.output_text)
        };
        // 接收端可能已因超时返回：发送失败是可接受的（结果已无人等待）。
        let _ = tx.send(result);
    });

    match rx.recv_timeout(deadline) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // 协作取消：流式 provider 在下一次帧/守卫检查点退出。
            cancel.store(true, AtomicOrdering::Relaxed);
            Err(format!(
                "{COMPACTION_TIMEOUT_ERROR_CODE}: manual compaction summarization timed out after {}s",
                deadline.as_secs()
            ))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err("compaction: summarization worker exited without a result".to_string())
        }
    }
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
mod tests {
    //! 手动压缩的纯逻辑单测（F1~F4 的可测面；验收测试在 `tests/slash_commands_acceptance.rs`）。
    use super::*;

    fn turn(role: &str, content: &str) -> TurnHistoryMessage {
        TurnHistoryMessage {
            role: role.to_string(),
            content: content.to_string(),
            ..Default::default()
        }
    }

    fn outcome(compacted: bool, reason: &str) -> ManualCompactionOutcome {
        ManualCompactionOutcome {
            compacted,
            reason: reason.to_string(),
            compressed_count: if compacted { 18 } else { 0 },
            kept_count: 6,
            before_tokens: 9_000,
            after_tokens: if compacted { 2_400 } else { 9_000 },
        }
    }

    #[test]
    fn compact_message_pruned_tool_results_satisfies_c7_contract() {
        let message = compact_outcome_message(&Ok(outcome(true, "pruned_tool_results")));
        assert!(message.contains("已压缩"), "{message}");
        assert!(message.contains("18"), "{message}");
        assert!(message.contains("6"), "{message}");
        assert!(message.contains("工具输出"), "{message}");
    }

    #[test]
    fn stage1_persistent_pruner_short_circuits_llm_and_persists_transcript() {
        let selection = crate::agent::config::ResolvedProviderSelection {
            requested_name: "unreachable".to_string(),
            provider_name: "unreachable".to_string(),
            protocol: crate::agent::provider::ProviderProtocol::OpenAiCompletions,
            // 不可达地址：若 Stage-1 未短路而误触发 Stage-2 LLM 调用，测试必失败
            base_url: "http://127.0.0.1:9/v1".to_string(),
            auth_type: crate::agent::provider::ProviderAuthType::Auto,
            api_key_env_var: "TEST_KEY".to_string(),
            api_key: Some("k".to_string()),
            model: "test-32k".to_string(),
            temperature: 0.2,
            max_output_tokens: 2048,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            capabilities: crate::agent::config::ProviderModelCapabilities {
                supports_tools: true,
                context_window_tokens: Some(32_000),
                ..Default::default()
            },
            thinking_param_pattern: crate::agent::config::ThinkingParamPattern::EffortStandard,
        };
        let provider = ProviderManager::new(selection);
        let sessions = Arc::new(RwLock::new(crate::agent::session::SessionStore::memory_only()));
        let sid = "stage1-short-circuit";
        let giant_tool = "z".repeat(48_000);
        let transcript = vec![
            serde_json::json!({ "role": "user", "content": "read 1" }),
            serde_json::json!({ "role": "assistant", "content": "", "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "Read", "arguments": "{}" } }] }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c1", "content": giant_tool }),
            serde_json::json!({ "role": "assistant", "content": "done 1" }),
            serde_json::json!({ "role": "user", "content": "read 2" }),
            serde_json::json!({ "role": "assistant", "content": "", "tool_calls": [{ "id": "c2", "type": "function", "function": { "name": "Read", "arguments": "{}" } }] }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c2", "content": giant_tool }),
            serde_json::json!({ "role": "assistant", "content": "done 2" }),
            serde_json::json!({ "role": "user", "content": "read 3" }),
            serde_json::json!({ "role": "assistant", "content": "", "tool_calls": [{ "id": "c3", "type": "function", "function": { "name": "Read", "arguments": "{}" } }] }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c3", "content": "small recent output 1" }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c4", "content": "small recent output 2" }),
            serde_json::json!({ "role": "assistant", "content": "done 3" }),
        ];
        {
            let mut store = sessions.write().unwrap();
            let _ = store.append_turn_fallible(Some(sid), "read 1", "done 1", None, Vec::new());
            let _ = store.append_turn_fallible(Some(sid), "read 2", "done 2", None, Vec::new());
            let _ = store.append_turn_fallible(
                Some(sid),
                "read 3",
                "done 3",
                Some(transcript),
                Vec::new(),
            );
        }

        let outcome = compact_session_with_sessions_for_mode(
            &sessions,
            provider,
            sid,
            CompactionMode::Auto,
            pony_protocol::harness_mode::HarnessMode::Standard,
        )
        .expect("Stage-1 应零 LLM 短路成功");
        assert!(outcome.compacted);
        assert_eq!(outcome.reason, "pruned_tool_results");
        assert_eq!(outcome.compressed_count, 2);
        assert!(outcome.after_tokens < outcome.before_tokens);

        let after = read_session_snapshot(&sessions, sid);
        assert_eq!(after.history.len(), 6, "Stage-1 短路不得改写对话文本历史");
        assert!(after.provider_native_transcript[2]["content"]
            .as_str()
            .unwrap()
            .contains(crate::agent::tool_pruner::PRUNE_MARKER));
        assert!(after.provider_native_transcript[6]["content"]
            .as_str()
            .unwrap()
            .contains(crate::agent::tool_pruner::PRUNE_MARKER));
    }

    #[test]
    fn compact_message_success_carries_both_counts() {
        let message = compact_outcome_message(&Ok(outcome(true, "compacted")));
        assert!(message.contains("已压缩"), "{message}");
        assert!(message.contains("18"), "{message}");
        assert!(message.contains("6"), "{message}");
    }

    #[test]
    fn compact_message_not_compacted_never_claims_compaction() {
        for reason in ["history_too_short", "below_threshold"] {
            let message = compact_outcome_message(&Ok(outcome(false, reason)));
            assert!(message.contains("无需压缩"), "{reason}: {message}");
            assert!(!message.contains("已压缩"), "{reason}: {message}");
        }
    }

    #[test]
    fn compact_message_error_carries_summary_without_fake_success() {
        let message = compact_outcome_message(&Err("boom: provider unreachable".to_string()));
        assert!(message.contains("provider unreachable"), "{message}");
        assert!(!message.contains("已压缩"), "{message}");
    }

    #[test]
    fn summary_body_detects_empty_summaries() {
        // 空串 / 仅空白
        assert!(summary_body(&wrap_summary_to_message("").content).is_empty());
        assert!(summary_body(&wrap_summary_to_message("   \n\t ").content).is_empty());
        // 只有标签壳：实质摘要为空
        assert!(summary_body(
            &wrap_summary_to_message("<session_summary>  </session_summary>").content
        )
        .is_empty());
        // 有实质内容
        assert!(!summary_body(
            &wrap_summary_to_message("<session_summary>goal: 压缩上下文</session_summary>").content
        )
        .is_empty());
        assert!(!summary_body(&wrap_summary_to_message("无标签的原始摘要").content).is_empty());
    }

    #[test]
    fn concurrent_suffix_preserves_appended_and_rejects_rewrites() {
        let base = vec![turn("user", "a"), turn("assistant", "b")];

        // 未变：无新增
        assert!(concurrent_suffix(&base, &base, "history").expect("unchanged").is_empty());

        // 追加：新增尾部必须原样返回（压缩期间到来的新轮次不能被覆盖丢失）
        let mut extended = base.clone();
        extended.push(turn("user", "c"));
        let suffix = concurrent_suffix(&base, &extended, "history").expect("extended");
        assert_eq!(suffix, vec![turn("user", "c")]);

        // 变短 / 被改写：不得覆盖，返回可辨识错误
        let shrunk = vec![turn("user", "a")];
        let error = concurrent_suffix(&base, &shrunk, "history").expect_err("shrunk must fail");
        assert!(error.contains(COMPACTION_HISTORY_CHANGED_ERROR_CODE), "{error}");

        let rewritten = vec![turn("user", "a"), turn("assistant", "ZZZ")];
        let error = concurrent_suffix(&base, &rewritten, "history").expect_err("rewritten must fail");
        assert!(error.contains(COMPACTION_HISTORY_CHANGED_ERROR_CODE), "{error}");
    }

    #[test]
    fn prefix_fork_compaction_request_preserves_roles_and_pruned_native_transcript() {
        let selection = crate::agent::config::ResolvedProviderSelection {
            requested_name: "deepseek".to_string(),
            provider_name: "deepseek".to_string(),
            protocol: crate::agent::provider::ProviderProtocol::OpenAiCompletions,
            base_url: "https://example.invalid/v1".to_string(),
            auth_type: crate::agent::provider::ProviderAuthType::Auto,
            api_key_env_var: "DEEPSEEK_API_KEY".to_string(),
            api_key: Some("test-key".to_string()),
            model: "deepseek-chat".to_string(),
            temperature: 0.2,
            max_output_tokens: 1024,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            capabilities: crate::agent::config::ProviderModelCapabilities {
                supports_tools: true,
                ..Default::default()
            },
            thinking_param_pattern: crate::agent::config::ThinkingParamPattern::EffortStandard,
        };
        let provider = ProviderManager::new(selection);
        let session = crate::agent::session::SessionStore::memory_only()
            .snapshot_at_readonly(Some("prefix-fork-test"), None, &[]);
        let to_compress = vec![turn("user", "请读文件"), turn("assistant", "已读取")];
        let mut compressible_native = vec![
            serde_json::json!({ "role": "user", "content": "请读文件" }),
            serde_json::json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "read", "arguments": "{}" } }]
            }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c1", "content": "k".repeat(12_000) }),
            serde_json::json!({ "role": "assistant", "content": "已读取" }),
        ];
        crate::agent::tool_pruner::prune_native_messages_in_place(&mut compressible_native);

        let request =
            build_compaction_request(&provider, &session, &to_compress, &compressible_native, pony_protocol::harness_mode::HarnessMode::Standard);
        assert!(
            !request.native_messages.is_empty(),
            "native-tool-flow 压缩请求必须走 prefix-fork native_messages"
        );
        assert!(request
            .native_messages
            .iter()
            .any(|msg| msg.get("role").and_then(Value::as_str) == Some("tool")
                && msg
                    .get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|c| c.contains(crate::agent::tool_pruner::PRUNE_MARKER))));
        assert!(request.input.iter().any(|m| {
            matches!(m.role, crate::agent::provider::ProviderRole::Developer)
                && m.content.starts_with("Previous assistant reply:")
        }));
    }

    fn spawn_fast_400_server() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
        let addr = listener.local_addr().expect("local_addr");
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                use std::io::{Read, Write};
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let resp = "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: 28\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"nope\"}}";
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        format!("http://{addr}/v1")
    }

    fn provider_with_url_and_window(base_url: String, window: u32) -> ProviderManager {
        let selection = crate::agent::config::ResolvedProviderSelection {
            requested_name: "test".to_string(),
            provider_name: "test".to_string(),
            protocol: crate::agent::provider::ProviderProtocol::OpenAiCompletions,
            base_url,
            auth_type: crate::agent::provider::ProviderAuthType::Auto,
            api_key_env_var: "TEST_KEY".to_string(),
            api_key: Some("k".to_string()),
            model: format!("test-{window}"),
            temperature: 0.2,
            max_output_tokens: 2048,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            capabilities: crate::agent::config::ProviderModelCapabilities {
                supports_tools: true,
                context_window_tokens: Some(window),
                ..Default::default()
            },
            thinking_param_pattern: crate::agent::config::ThinkingParamPattern::EffortStandard,
        };
        ProviderManager::new(selection)
    }

    fn unreachable_provider_with_window(window: u32) -> ProviderManager {
        let selection = crate::agent::config::ResolvedProviderSelection {
            requested_name: "unreachable".to_string(),
            provider_name: "unreachable".to_string(),
            protocol: crate::agent::provider::ProviderProtocol::OpenAiCompletions,
            base_url: "http://127.0.0.1:9/v1".to_string(),
            auth_type: crate::agent::provider::ProviderAuthType::Auto,
            api_key_env_var: "TEST_KEY".to_string(),
            api_key: Some("k".to_string()),
            model: format!("test-{window}"),
            temperature: 0.2,
            max_output_tokens: 2048,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            capabilities: crate::agent::config::ProviderModelCapabilities {
                supports_tools: true,
                context_window_tokens: Some(window),
                ..Default::default()
            },
            thinking_param_pattern: crate::agent::config::ThinkingParamPattern::EffortStandard,
        };
        ProviderManager::new(selection)
    }

    fn make_trace_with_measured(turn_id: &str, measured: u64) -> crate::agent::session::TurnTraceRecord {
        serde_json::from_value(serde_json::json!({
            "turnId": turn_id,
            "title": "t",
            "phase": "completed",
            "inputTokens": measured,
            "contextInputTokens": measured,
            "outputTokens": 100,
            "updatedAt": 1
        }))
        .expect("valid TurnTraceRecord json")
    }

    #[test]
    fn stage1_model_switch_checks_target_threshold_not_larger_provider() {
        // 切换场景：旧 provider 200k，目标 provider 16k（阈值 ~11k）。
        // 裁剪后残留 ~15k：低于 200k 但仍高于 16k 目标阈值，Stage-1 绝不可误短路！
        let larger = provider_with_url_and_window(spawn_fast_400_server(), 200_000);
        let target_small = unreachable_provider_with_window(16_000);
        let sessions = Arc::new(RwLock::new(crate::agent::session::SessionStore::memory_only()));
        let sid = "model-switch-target-threshold";
        let giant_tool = "a".repeat(20_000);
        let kept_large_tail = "b".repeat(52_000); // ~13k tokens, protected tail -> post_layered > 11k
        let transcript = vec![
            serde_json::json!({ "role": "user", "content": "u1" }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c1", "content": giant_tool }),
            serde_json::json!({ "role": "assistant", "content": "a1" }),
            serde_json::json!({ "role": "user", "content": "u2" }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c2", "content": kept_large_tail }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c3", "content": "small" }),
            serde_json::json!({ "role": "assistant", "content": "a2" }),
        ];
        {
            let mut store = sessions.write().unwrap();
            let _ = store.append_turn_fallible(Some(sid), "u1", "a1", None, Vec::new());
            let _ = store.append_turn_fallible(Some(sid), "u2", "a2", Some(transcript), Vec::new());
        }

        // 因为 Stage-1 必须判定仍高于 target_small 阈值并转入 Stage-2（unreachable 127.0.0.1:9），
        // 所以调用应返回 Err（网络失败），而非误短路 Ok(pruned_tool_results)！
        let result = compact_session_with_sessions_for_mode_and_threshold(
            &sessions,
            larger,
            Some(&target_small),
            sid,
            CompactionMode::Auto,
            pony_protocol::harness_mode::HarnessMode::Standard,
        );
        assert!(
            result.is_err(),
            "post-prune pressure exceeds target_small window; Stage-1 must NOT short-circuit against larger provider: {result:?}"
        );
    }

    #[test]
    fn stage1_invalidates_stale_measured_usage_and_preserves_prior_summary() {
        let provider = unreachable_provider_with_window(32_000);
        let sessions = Arc::new(RwLock::new(crate::agent::session::SessionStore::memory_only()));
        let sid = "stage1-watermark-and-summary";
        let prior_summary = "<session_summary>previous stage-2 summary</session_summary>";
        let giant_tool = "z".repeat(80_000);
        let transcript = vec![
            serde_json::json!({ "role": "user", "content": prior_summary }),
            serde_json::json!({ "role": "user", "content": "read 1" }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c1", "content": giant_tool }),
            serde_json::json!({ "role": "assistant", "content": "done 1" }),
            serde_json::json!({ "role": "user", "content": "read 2" }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c2", "content": "ok 1" }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c3", "content": "ok 2" }),
            serde_json::json!({ "role": "assistant", "content": "done 2" }),
        ];
        {
            let mut store = sessions.write().unwrap();
            let _ = store.append_turn_fallible(Some(sid), prior_summary, "ack", None, Vec::new());
            let _ = store.append_turn_fallible(Some(sid), "read 1", "done 1", None, Vec::new());
            let _ = store.append_turn_fallible(Some(sid), "read 2", "done 2", Some(transcript), Vec::new());
            // 注入压缩前的真实高水位 usage（28k > 32k 窗口阈值 ~24k）
            store.record_turn_trace(Some(sid), make_trace_with_measured("turn-pre-compact", 28_000));
        }

        // 第一次：Stage-1 剪枝把 28k 拉回到阈值以下，零 LLM 短路成功。
        let first = compact_session_with_sessions_for_mode(
            &sessions,
            provider.clone(),
            sid,
            CompactionMode::CheckThreshold,
            pony_protocol::harness_mode::HarnessMode::Standard,
        )
        .expect("first Stage-1 must short-circuit");
        assert!(first.compacted);
        assert_eq!(first.reason, "pruned_tool_results");

        // 校验：先前 Stage-2 摘要完好无损，且 last_context_input_tokens 已失效为 None。
        let snap = read_session_snapshot(&sessions, sid);
        assert_eq!(snap.history[0].content, prior_summary);
        assert_eq!(snap.provider_native_transcript[0]["content"], prior_summary);
        assert_eq!(crate::agent::session::last_context_input_tokens(&snap), None);

        // 立即重入 CheckThreshold（尚未有新 provider usage）：必须返回 below_threshold，绝不误触发 Stage-2！
        let second = compact_session_with_sessions_for_mode(
            &sessions,
            provider,
            sid,
            CompactionMode::CheckThreshold,
            pony_protocol::harness_mode::HarnessMode::Standard,
        )
        .expect("re-entry after Stage-1 must not hit Stage-2");
        assert!(!second.compacted);
        assert_eq!(second.reason, "below_threshold");
    }

    #[test]
    fn stage1_valid_measured_does_not_falsely_trip_post_prune_spike_guard() {
        // 100k 窗口（阈值 ~80k）：base_transcript 约 40k（含一个 120k chars ≈ 30k tokens 可剪工具输出），
        // raw_measured = 110k（合法：110k <= 40k*3 + 64k = 184k）。
        // 剪枝省 ~28k 后 adjusted_measured ≈ 82k > 80k，仍超阈值，绝不能因为 post_layered 降到 12k
        // 就把 82k 误判为毛刺而错误短路！
        let provider = provider_with_url_and_window(spawn_fast_400_server(), 100_000);
        let sessions = Arc::new(RwLock::new(crate::agent::session::SessionStore::memory_only()));
        let sid = "stage1-valid-measured-no-false-spike";
        let giant_old = "a".repeat(120_000);
        let tail_payload = "b".repeat(20_000);
        let transcript = vec![
            serde_json::json!({ "role": "user", "content": "u1" }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c1", "content": giant_old }),
            serde_json::json!({ "role": "assistant", "content": "a1" }),
            serde_json::json!({ "role": "user", "content": "u2" }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c2", "content": tail_payload }),
            serde_json::json!({ "role": "tool", "tool_call_id": "c3", "content": "ok" }),
            serde_json::json!({ "role": "assistant", "content": "a2" }),
        ];
        {
            let mut store = sessions.write().unwrap();
            let _ = store.append_turn_fallible(Some(sid), "u1", "a1", None, Vec::new());
            let _ = store.append_turn_fallible(Some(sid), "u2", "a2", Some(transcript), Vec::new());
            store.record_turn_trace(Some(sid), make_trace_with_measured("turn-high-valid", 110_000));
        }

        let result = compact_session_with_sessions_for_mode(
            &sessions,
            provider,
            sid,
            CompactionMode::Auto,
            pony_protocol::harness_mode::HarnessMode::Standard,
        );
        assert!(
            result.is_err(),
            "adjusted_measured (~82k) still exceeds 80k threshold; Stage-1 must NOT falsely short-circuit: {result:?}"
        );
    }

    #[test]
    fn stage2_prune_retained_tail_transcript_handles_empty_short_and_long() {
        let mut empty: Vec<Value> = Vec::new();
        prune_retained_tail_transcript("s", &mut empty);
        assert!(empty.is_empty());

        let big = "k".repeat(12_000);
        let mut short = vec![
            serde_json::json!({ "role": "tool", "tool_call_id": "t1", "content": big }),
            serde_json::json!({ "role": "tool", "tool_call_id": "t2", "content": big }),
        ];
        prune_retained_tail_transcript("s", &mut short);
        assert_eq!(short[0]["content"].as_str().unwrap().len(), 12_000);
        assert_eq!(short[1]["content"].as_str().unwrap().len(), 12_000);

        let mut long = vec![
            serde_json::json!({ "role": "tool", "tool_call_id": "t1", "content": big }),
            serde_json::json!({ "role": "tool", "tool_call_id": "t2", "content": big }),
            serde_json::json!({ "role": "tool", "tool_call_id": "t3", "content": big }),
        ];
        prune_retained_tail_transcript("s", &mut long);
        assert!(long[0]["content"]
            .as_str()
            .unwrap()
            .contains(crate::agent::tool_pruner::PRUNE_MARKER));
        assert_eq!(long[1]["content"].as_str().unwrap().len(), 12_000);
        assert_eq!(long[2]["content"].as_str().unwrap().len(), 12_000);
    }
}
