//! 子智能体三模式（Fresh / Fork / Resume）解析、True KV-Cache Prefix-Fork 边界裁剪
//! 以及跨模型 failover 时的推理签名清洗。

use crate::agent::config::ResolvedProviderSelection;
use pony_protocol::tool_pruner::recover_incomplete_tool_roundtrips;
use serde_json::Value;

/// 子智能体上下文模式（领域无关、按信息隔离与上下文依赖第一性原理划分）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SubagentContextMode {
    /// 默认全新上下文：子任务边界清晰、仅凭 prompt 即可独立完成。
    Fresh,
    /// 分叉已有会话前缀创建新子智能体（`"parent"` 或既有 `<subagent_id>`）。
    Fork { source_session_id: String },
    /// 原地续跑某个既有子智能体会话（沿用其完整历史与状态）。
    Resume { subagent_id: String },
}

/// 解析 `subagent` 工具调用的上下文模式（兼容旧字段 `fork_context: true`）。
///
/// 规则：
/// 1. `fork_from`（或 `fork_context: true`）与 `resume_subagent_id` 严格互斥；
/// 2. `fork_from = "parent"` 解析为当前父会话 ID（缺失父会话时 fail-closed）；
/// 3. `fork_from = "<subagent_id>"` 直接作为分叉源会话 ID；
/// 4. 仅传旧字段 `fork_context: Some(true)` 且无父会话时沿用历史无操作语义返回 `Fresh`。
pub(crate) fn resolve_subagent_context_mode(
    fork_from: Option<&str>,
    fork_context: Option<bool>,
    resume_subagent_id: Option<&str>,
    parent_session_id: Option<&str>,
) -> Result<SubagentContextMode, String> {
    let explicit_fork = fork_from.map(str::trim).filter(|s| !s.is_empty());
    let legacy_fork = fork_context.unwrap_or(false);
    let resume_id = resume_subagent_id.map(str::trim).filter(|s| !s.is_empty());

    if (explicit_fork.is_some() || legacy_fork) && resume_id.is_some() {
        return Err(
            "subagent_invalid_mode: `fork_from`/`fork_context` 与 `resume_subagent_id` 互斥，请仅指定一种上下文模式"
                .to_string(),
        );
    }

    if let Some(id) = resume_id {
        return Ok(SubagentContextMode::Resume {
            subagent_id: id.to_string(),
        });
    }

    if let Some(target) = explicit_fork {
        if target.eq_ignore_ascii_case("parent") {
            let parent = parent_session_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "subagent_invalid_mode: `fork_from=\"parent\"` 需要有效的父会话上下文"
                        .to_string()
                })?;
            return Ok(SubagentContextMode::Fork {
                source_session_id: parent.to_string(),
            });
        }
        return Ok(SubagentContextMode::Fork {
            source_session_id: target.to_string(),
        });
    }

    if legacy_fork {
        if let Some(parent) = parent_session_id.map(str::trim).filter(|s| !s.is_empty()) {
            return Ok(SubagentContextMode::Fork {
                source_session_id: parent.to_string(),
            });
        }
    }

    Ok(SubagentContextMode::Fresh)
}


/// 子智能体目标会话解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubagentSessionPlan {
    pub(crate) session_id: String,
    pub(crate) fork_from_session_id: Option<String>,
    pub(crate) worktree_reuse: bool,
    pub(crate) resume_existing: bool,
}

/// 解析子智能体目标会话 ID、分叉源会话 ID 以及是否复用 worktree。
/// `resume_subagent_id` 必须指向 `subagent-` 前缀的子智能体会话，防止劫持主会话或 teammate 会话。
#[expect(clippy::fn_params_excessive_bools, reason = "single boolean flag mirrors tool schema use_worktree")]
pub(crate) fn plan_subagent_session_target(
    fork_from: Option<&str>,
    fork_context: Option<bool>,
    resume_subagent_id: Option<&str>,
    parent_session_id: Option<&str>,
    use_worktree: bool,
) -> Result<SubagentSessionPlan, String> {
    match resolve_subagent_context_mode(
        fork_from,
        fork_context,
        resume_subagent_id,
        parent_session_id,
    )? {
        SubagentContextMode::Resume { subagent_id } => {
            if !subagent_id.starts_with("subagent-") {
                return Err(format!(
                    "subagent_invalid_mode: `resume_subagent_id` 必须指向既有子智能体会话（`subagent-...`），拒绝恢复 `{subagent_id}`"
                ));
            }
            Ok(SubagentSessionPlan {
                session_id: subagent_id,
                fork_from_session_id: None,
                worktree_reuse: use_worktree,
                resume_existing: true,
            })
        }
        SubagentContextMode::Fork { source_session_id } => Ok(SubagentSessionPlan {
            session_id: format!("subagent-{}", uuid::Uuid::new_v4()),
            fork_from_session_id: Some(source_session_id),
            worktree_reuse: false,
            resume_existing: false,
        }),
        SubagentContextMode::Fresh => Ok(SubagentSessionPlan {
            session_id: format!("subagent-{}", uuid::Uuid::new_v4()),
            fork_from_session_id: None,
            worktree_reuse: false,
            resume_existing: false,
        }),
    }
}

fn is_anthropic_tool_result_user_message(message: &Value) -> bool {
    if message.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    message
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks
                .iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
        })
}

/// 为 `fork_from` 裁剪原生 transcript 边界：
/// 先用 `recover_incomplete_tool_roundtrips` 闭合/修复中断源会话里可能悬空的半截工具往返，
/// 再保留至最后一条已完成进展（`assistant` / `tool` / Anthropic `tool_result`），
/// 去掉尚未得到回复的尾部悬空 `user` 提示或孤立 `<system-reminder>`。
fn repair_anthropic_tool_roundtrips(transcript: Vec<Value>) -> Vec<Value> {
    let mut result = Vec::with_capacity(transcript.len() + 2);
    let mut pending_ids: Vec<String> = Vec::new();
    let flush_pending_as_user = |out: &mut Vec<Value>, pending: &mut Vec<String>| {
        if pending.is_empty() {
            return;
        }
        let blocks: Vec<Value> = pending
            .drain(..)
            .map(|id| {
                serde_json::json!({
                    "type": "tool_result",
                    "tool_use_id": id,
                    "content": "[interrupted before tool result]",
                    "is_error": true,
                })
            })
            .collect();
        out.push(serde_json::json!({"role": "user", "content": blocks}));
    };

    for mut msg in transcript {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "assistant" {
            flush_pending_as_user(&mut result, &mut pending_ids);
            if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                        if let Some(id) = b.get("id").and_then(Value::as_str) {
                            pending_ids.push(id.to_string());
                        }
                    }
                }
            }
            result.push(msg);
        } else if role == "user" {
            if let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) {
                let mut seen = Vec::new();
                blocks.retain(|b| {
                    if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                        return true;
                    }
                    let Some(id) = b.get("tool_use_id").and_then(Value::as_str) else {
                        return false;
                    };
                    if pending_ids.iter().any(|p| p == id) {
                        seen.push(id.to_string());
                        true
                    } else {
                        false
                    }
                });
                if !pending_ids.is_empty() {
                    let missing: Vec<String> = pending_ids
                        .drain(..)
                        .filter(|id| !seen.iter().any(|s| s == id))
                        .collect();
                    for id in missing {
                        blocks.push(serde_json::json!({
                            "type": "tool_result",
                            "tool_use_id": id,
                            "content": "[interrupted before tool result]",
                            "is_error": true,
                        }));
                    }
                }
                if blocks.is_empty() {
                    continue;
                }
                result.push(msg);
            } else {
                flush_pending_as_user(&mut result, &mut pending_ids);
                result.push(msg);
            }
        } else {
            flush_pending_as_user(&mut result, &mut pending_ids);
            result.push(msg);
        }
    }
    flush_pending_as_user(&mut result, &mut pending_ids);
    result
}

pub(crate) fn seed_completed_native_transcript(transcript: &[Value]) -> Vec<Value> {
    if transcript.is_empty() {
        return Vec::new();
    }
    let repaired = repair_anthropic_tool_roundtrips(recover_incomplete_tool_roundtrips(transcript));
    let Some(last_progress_idx) = repaired.iter().rposition(|msg| {
        matches!(
            msg.get("role").and_then(Value::as_str),
            Some("assistant" | "tool")
        ) || is_anthropic_tool_result_user_message(msg)
    }) else {
        return Vec::new();
    };
    repaired.into_iter().take(last_progress_idx + 1).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TranscriptWireShape {
    Neutral,
    OpenAi,
    Anthropic,
}

fn detect_transcript_wire_shape(transcript: &[Value]) -> TranscriptWireShape {
    for msg in transcript {
        if matches!(
            msg.get("role").and_then(Value::as_str),
            Some("tool" | "system" | "developer")
        ) || msg.get("tool_calls").is_some()
            || msg.get("reasoning_content").is_some()
            || msg.get("reasoning_details").is_some()
        {
            return TranscriptWireShape::OpenAi;
        }
        if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("image_url") {
                    return TranscriptWireShape::OpenAi;
                }
                if matches!(
                    block.get("type").and_then(Value::as_str),
                    Some("tool_use" | "tool_result" | "thinking" | "redacted_thinking")
                ) {
                    return TranscriptWireShape::Anthropic;
                }
            }
        }
    }
    TranscriptWireShape::Neutral
}

#[expect(clippy::fn_params_excessive_bools, reason = "single boolean selects Anthropic vs OpenAI wire stripping")]
fn strip_cross_model_thinking_blocks(transcript: Vec<Value>, is_anthropic_target: bool) -> Vec<Value> {
    let mut cleaned = Vec::with_capacity(transcript.len());
    for mut msg in transcript {
        if is_anthropic_target {
            if let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) {
                blocks.retain(|b| {
                    !matches!(
                        b.get("type").and_then(Value::as_str),
                        Some("thinking" | "redacted_thinking")
                    )
                });
                if blocks.is_empty() {
                    continue;
                }
            }
        } else if let Some(obj) = msg.as_object_mut() {
            obj.remove("reasoning_content");
            obj.remove("reasoning_details");
        }
        cleaned.push(msg);
    }
    repair_anthropic_tool_roundtrips(recover_incomplete_tool_roundtrips(&cleaned))
}

/// 按目标模型/协议对分叉出来的 `provider_native_transcript` 做兼容性清洗：
/// - 同协议且同模型（True KV-Cache Prefix-Fork）：**零改写**，逐字节保留以最大化 KV Cache 命中；
/// - 跨协议（OpenAI <-> Anthropic）：返回空向量，由上层无缝回退到归一化 `history`；
/// - 同协议跨模型或源/目标模型元信息未知（fail-closed）：剥离模型绑定的 thinking/signature 与 reasoning 字段，
///   避免目标模型因异构签名返回 HTTP 400，同时保留已完成的工具调用与结果上下文。
pub(crate) fn sanitize_forked_native_transcript(
    transcript: Vec<Value>,
    source_provider: Option<&str>,
    source_model: Option<&str>,
    target_selection: Option<&ResolvedProviderSelection>,
) -> Vec<Value> {
    if transcript.is_empty() {
        return Vec::new();
    }
    let shape = detect_transcript_wire_shape(&transcript);
    let Some(target) = target_selection else {
        // 目标模型未知时 fail-closed：按检测到的线格式剥离模型绑定推理字段，绝不裸透传异构签名。
        return strip_cross_model_thinking_blocks(transcript, shape == TranscriptWireShape::Anthropic);
    };
    let is_anthropic_target = target.protocol.is_anthropic();
    if (is_anthropic_target && shape == TranscriptWireShape::OpenAi)
        || (!is_anthropic_target && shape == TranscriptWireShape::Anthropic)
    {
        return Vec::new();
    }

    let same_provider = source_provider
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|src| src.eq_ignore_ascii_case(&target.provider_name));
    let same_model = source_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|src| src.eq_ignore_ascii_case(&target.model));

    if same_provider && same_model {
        return transcript;
    }

    strip_cross_model_thinking_blocks(transcript, is_anthropic_target)
}

fn hydrate_if_needed(
    shared: &std::sync::RwLock<pony_storage::session::SessionStore>,
    session_id: &str,
) {
    let needs = {
        let guard = shared.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.needs_hydration(session_id)
    };
    if needs {
        let mut guard = shared.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = guard.hydrate_session(session_id);
    }
}

/// 在 `HostTurnEngine` 启动前对 `resume_subagent_id` 做存储层存在性与 workspace 隔离校验（fail-closed）。
pub(crate) fn validate_resume_target_in_store(
    shared: Option<&std::sync::RwLock<pony_storage::session::SessionStore>>,
    target_session_id: &str,
    caller_workspace_id: Option<&str>,
) -> Result<(), String> {
    let Some(shared) = shared else {
        return Ok(());
    };
    hydrate_if_needed(shared, target_session_id);
    let guard = shared.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(existing) = guard.get_session(target_session_id) else {
        return Err(format!(
            "subagent_not_found: resume_subagent_id `{target_session_id}` 不存在，无法原地续跑"
        ));
    };
    if let (Some(caller_ws), Some(target_ws)) = (
        caller_workspace_id.map(str::trim).filter(|s| !s.is_empty()),
        existing.workspace_id.as_deref().map(str::trim).filter(|s| !s.is_empty()),
    ) {
        if caller_ws != target_ws {
            return Err(format!(
                "subagent_invalid_mode: 拒绝跨工作区续跑子智能体会话 `{target_session_id}`"
            ));
        }
    }
    Ok(())
}

/// 在 `HostTurnEngine` 启动前为 `fork_from` / `fork_context` 拉取并校验源会话快照（支持 sparse hydration + workspace 隔离）。
pub(crate) type ValidatedForkContext = (
    Option<String>,
    Vec<pony_storage::session::TurnHistoryMessage>,
    Vec<Value>,
);

#[expect(clippy::fn_params_excessive_bools, reason = "single boolean carries legacy fork_context compatibility flag")]
pub(crate) fn load_validated_fork_context(
    shared: Option<&std::sync::RwLock<pony_storage::session::SessionStore>>,
    parent_session_id: Option<&str>,
    explicit_fork_source_id: Option<&str>,
    legacy_fork_context: bool,
    caller_workspace_id: Option<&str>,
    target_selection: Option<&ResolvedProviderSelection>,
    seed_history_fn: impl FnOnce(Vec<pony_storage::session::TurnHistoryMessage>) -> Vec<pony_storage::session::TurnHistoryMessage>,
) -> Result<ValidatedForkContext, String> {
    let Some(shared) = shared else {
        return Ok((None, Vec::new(), Vec::new()));
    };
    let parent_id = parent_session_id.map(str::trim).filter(|v| !v.is_empty());
    if let Some(pid) = parent_id {
        hydrate_if_needed(shared, pid);
    }
    let fork_src = explicit_fork_source_id
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or(if legacy_fork_context { parent_id } else { None });
    if let Some(src_id) = fork_src {
        if Some(src_id) != parent_id {
            hydrate_if_needed(shared, src_id);
        }
    }
    let sessions = shared.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let parent_ws = parent_id.and_then(|pid| sessions.snapshot_at_readonly(Some(pid), None, &[]).workspace_id);
    let Some(src_id) = fork_src else {
        return Ok((parent_ws, Vec::new(), Vec::new()));
    };
    let is_explicit = explicit_fork_source_id
        .map(str::trim)
        .is_some_and(|v| !v.is_empty());
    let exists = sessions.get_session(src_id).is_some();
    if is_explicit && !exists {
        return Err(format!(
            "subagent_not_found: fork_from 源会话 `{src_id}` 不存在"
        ));
    }
    let snap = sessions.snapshot_at_readonly(Some(src_id), None, &[]);
    if Some(src_id) != parent_id {
        let effective_caller_ws = caller_workspace_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(parent_ws.as_deref());
        if let (Some(cws), Some(sws)) = (
            effective_caller_ws,
            snap.workspace_id.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        ) {
            if cws != sws {
                return Err(format!(
                    "subagent_invalid_mode: 拒绝跨工作区分叉会话 `{src_id}`"
                ));
            }
        }
    }
    let last_trace = snap
        .turn_trace_history
        .iter()
        .rev()
        .find(|t| t.provider_model.is_some() || t.provider_name.is_some());
    let seeded_native = seed_completed_native_transcript(&snap.provider_native_transcript);
    let native = sanitize_forked_native_transcript(
        seeded_native,
        last_trace.and_then(|t| t.provider_name.as_deref()),
        last_trace.and_then(|t| t.provider_model.as_deref()),
        target_selection,
    );
    let history = seed_history_fn(snap.history);
    Ok((parent_ws.or(snap.workspace_id), history, native))
}


/// 校验 `resume_subagent_id` / `fork_from="<subagent_id>"` 的父会话归属与活跃态，防跨父会话越权与并发踩踏。
pub(crate) fn validate_subagent_target_ownership<'a>(
    parent_session_id: Option<&str>,
    plan: &SubagentSessionPlan,
    runs: impl IntoIterator<Item = &'a crate::agent::orchestration::SubagentRunRecord>,
) -> Result<(), String> {
    let caller_parent = parent_session_id.map(str::trim).filter(|s| !s.is_empty());
    let all: Vec<_> = runs.into_iter().collect();
    if plan.resume_existing {
        if let Some(rec) = all.iter().find(|r| r.session_id == plan.session_id) {
            if rec.parent_session_id.as_deref() != caller_parent
                && (rec.parent_session_id.is_some() || caller_parent.is_some())
            {
                return Err(format!(
                    "subagent_invalid_mode: 拒绝续跑不属于当前父会话的子智能体 `{}`",
                    plan.session_id
                ));
            }
            if rec.status.is_running() {
                return Err(format!(
                    "subagent_invalid_mode: 子智能体 `{}` 仍在运行中，请先等待其结束或中断后再续跑",
                    plan.session_id
                ));
            }
        }
    }
    if let Some(src_id) = plan
        .fork_from_session_id
        .as_deref()
        .filter(|s| s.starts_with("subagent-"))
    {
        if let Some(rec) = all.iter().find(|r| r.session_id == src_id) {
            if rec.parent_session_id.as_deref() != caller_parent
                && (rec.parent_session_id.is_some() || caller_parent.is_some())
            {
                return Err(format!(
                    "subagent_invalid_mode: 拒绝分叉不属于当前父会话的子智能体 `{src_id}`"
                ));
            }
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker thread forwards independent scope, cancellation, permit, and isolation handles"
)]
pub(crate) fn spawn_scoped_worker_thread<T, G, F>(
    child_depth: u32,
    worker_scope: Option<std::sync::Arc<crate::agent::subagent_runtime::SubagentRuntimeScope>>,
    worker_cancel_token: Option<crate::agent::cancel_tree::CancelToken>,
    worker_turn_cancel: std::sync::Arc<pony_protocol::budget::CancellationToken>,
    inflight: G,
    inherited_isolation: Option<std::sync::Arc<crate::agent::runtime_isolation::RuntimeIsolationScope>>,
    inherited_team: std::sync::Arc<crate::agent::orchestration_registry::TeamRegistry>,
    run_turn: F,
) -> (
    std::thread::JoinHandle<()>,
    std::sync::mpsc::Receiver<Result<T, String>>,
)
where
    T: Send + 'static,
    G: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel::<Result<T, String>>();
    let worker = std::thread::spawn(move || {
        let run_worker = move || {
            let _scope_ctx =
                worker_scope.map(crate::agent::subagent_runtime::enter_active_subagent_scope);
            let _depth_guard = crate::agent::subagent_runtime::enter_subagent_depth(child_depth);
            if worker_cancel_token
                .as_ref()
                .is_some_and(crate::agent::cancel_tree::CancelToken::is_cancelled)
                || worker_turn_cancel.is_cancelled()
            {
                let _ = tx.send(Err("subagent_cancelled".to_string()));
                return;
            }
            let _inflight = inflight;
            let _ = tx.send(run_turn());
        };
        if let Some(iso) = inherited_isolation {
            iso.enter_arc(run_worker);
        } else {
            crate::agent::orchestration_registry::with_team_registry(inherited_team, run_worker);
        }
    });
    (worker, rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::config::{ProviderModelCapabilities, ThinkingParamPattern};
    use pony_protocol::provider_types::{ProviderAuthType, ProviderProtocol};
    use serde_json::json;

    fn selection(protocol: ProviderProtocol, provider: &str, model: &str) -> ResolvedProviderSelection {
        ResolvedProviderSelection {
            requested_name: provider.to_string(),
            provider_name: provider.to_string(),
            protocol,
            base_url: "https://example.invalid/v1".to_string(),
            auth_type: ProviderAuthType::Auto,
            api_key_env_var: "KEY".to_string(),
            api_key: Some("k".to_string()),
            model: model.to_string(),
            temperature: 0.2,
            max_output_tokens: 4096,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            capabilities: ProviderModelCapabilities::default(),
            thinking_param_pattern: ThinkingParamPattern::None,
        }
    }

    #[test]
    fn context_mode_resolves_fresh_fork_resume_and_rejects_conflict() {
        assert_eq!(
            resolve_subagent_context_mode(None, None, None, Some("p1")).unwrap(),
            SubagentContextMode::Fresh
        );
        assert_eq!(
            resolve_subagent_context_mode(Some("parent"), None, None, Some("p1")).unwrap(),
            SubagentContextMode::Fork {
                source_session_id: "p1".to_string()
            }
        );
        assert_eq!(
            resolve_subagent_context_mode(Some("subagent-abc"), None, None, Some("p1")).unwrap(),
            SubagentContextMode::Fork {
                source_session_id: "subagent-abc".to_string()
            }
        );
        assert_eq!(
            resolve_subagent_context_mode(None, Some(true), None, Some("p1")).unwrap(),
            SubagentContextMode::Fork {
                source_session_id: "p1".to_string()
            }
        );
        assert_eq!(
            resolve_subagent_context_mode(None, None, Some("subagent-xyz"), Some("p1")).unwrap(),
            SubagentContextMode::Resume {
                subagent_id: "subagent-xyz".to_string()
            }
        );
        assert!(resolve_subagent_context_mode(Some("parent"), None, Some("subagent-xyz"), Some("p1")).is_err());
        assert!(resolve_subagent_context_mode(None, Some(true), Some("subagent-xyz"), Some("p1")).is_err());
        assert!(resolve_subagent_context_mode(Some("parent"), None, None, None).is_err());
    }

    #[test]
    fn same_model_fork_preserves_native_transcript_byte_for_byte() {
        let transcript = vec![
            json!({"role": "user", "content": "step 1"}),
            json!({
                "role": "assistant",
                "reasoning_content": "deep thought",
                "content": "done"
            }),
        ];
        let target = selection(ProviderProtocol::OpenAiCompletions, "deepseek", "deepseek-v4");
        let out = sanitize_forked_native_transcript(
            transcript.clone(),
            Some("deepseek"),
            Some("deepseek-v4"),
            Some(&target),
        );
        assert_eq!(out, transcript);
    }

    #[test]
    fn cross_model_failover_strips_incompatible_thinking_but_keeps_tool_progress() {
        // Anthropic cross-model: strips thinking & redacted_thinking, keeps tool_use & tool_result
        let anth_transcript = vec![
            json!({"role": "user", "content": "gather info"}),
            json!({
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "secret", "signature": "sig-model-a"},
                    {"type": "redacted_thinking", "data": "opaque"},
                    {"type": "tool_use", "id": "tu_1", "name": "lookup", "input": {"q": "x"}}
                ]
            }),
            json!({
                "role": "user",
                "content": [
                    {"type": "tool_result", "tool_use_id": "tu_1", "content": "found"}
                ]
            }),
        ];
        let anth_target = selection(ProviderProtocol::AnthropicMessages, "anthropic", "claude-opus-4");
        let cleaned_anth = sanitize_forked_native_transcript(
            anth_transcript,
            Some("anthropic"),
            Some("claude-sonnet-4"),
            Some(&anth_target),
        );
        assert_eq!(cleaned_anth.len(), 3);
        let asst_blocks = cleaned_anth[1]["content"].as_array().unwrap();
        assert_eq!(asst_blocks.len(), 1);
        assert_eq!(asst_blocks[0]["type"], "tool_use");

        // OpenAI cross-model: strips reasoning_content, keeps tool_calls & tool result
        let oai_transcript = vec![
            json!({"role": "user", "content": "gather info"}),
            json!({
                "role": "assistant",
                "reasoning_content": "model-a cot",
                "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "lookup", "arguments": "{}"}}]
            }),
            json!({"role": "tool", "tool_call_id": "c1", "content": "found"}),
        ];
        let oai_target = selection(ProviderProtocol::OpenAiCompletions, "openai", "gpt-5.4");
        let cleaned_oai = sanitize_forked_native_transcript(
            oai_transcript,
            Some("deepseek"),
            Some("deepseek-v4"),
            Some(&oai_target),
        );
        assert_eq!(cleaned_oai.len(), 3);
        assert!(cleaned_oai[1].get("reasoning_content").is_none());
        assert!(cleaned_oai[1].get("tool_calls").is_some());
    }

    #[test]
    fn cross_protocol_failover_clears_native_transcript_for_history_fallback() {
        let oai_transcript = vec![
            json!({"role": "user", "content": "start"}),
            json!({
                "role": "assistant",
                "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "lookup", "arguments": "{}"}}]
            }),
            json!({"role": "tool", "tool_call_id": "c1", "content": "ok"}),
        ];
        let anth_target = selection(ProviderProtocol::AnthropicMessages, "anthropic", "claude-sonnet-4");
        let out = sanitize_forked_native_transcript(
            oai_transcript,
            Some("deepseek"),
            Some("deepseek-v4"),
            Some(&anth_target),
        );
        assert!(out.is_empty());
    }

    #[test]
    fn seed_completed_native_transcript_preserves_aborted_subagent_tool_hops_and_trims_dangling_user() {
        let transcript = vec![
            json!({"role": "user", "content": "task"}),
            json!({
                "role": "assistant",
                "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "lookup", "arguments": "{}"}}]
            }),
            json!({"role": "tool", "tool_call_id": "c1", "content": "result 1"}),
            json!({"role": "user", "content": "unanswered trailing prompt"}),
        ];
        let seeded = seed_completed_native_transcript(&transcript);
        assert_eq!(seeded.len(), 3);
        assert_eq!(seeded[2]["role"], "tool");
    }

    #[test]
    fn seed_completed_native_transcript_repairs_dangling_anthropic_tool_use() {
        let transcript = vec![
            json!({"role": "user", "content": "audit"}),
            json!({
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "checking"},
                    {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}}
                ]
            }),
        ];
        let seeded = seed_completed_native_transcript(&transcript);
        assert_eq!(seeded.len(), 3, "必须为悬空 tool_use 补齐合成 tool_result");
        assert_eq!(seeded[2]["role"], "user");
        assert_eq!(seeded[2]["content"][0]["type"], "tool_result");
        assert_eq!(seeded[2]["content"][0]["tool_use_id"], "toolu_1");
        assert_eq!(seeded[2]["content"][0]["is_error"], true);
    }

    #[test]
    fn sanitize_fails_closed_when_source_or_target_metadata_missing() {
        let anthropic_transcript = vec![
            json!({"role": "user", "content": "q"}),
            json!({
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "secret", "signature": "sig-x"},
                    {"type": "text", "text": "ans"}
                ]
            }),
        ];
        let target = selection(ProviderProtocol::AnthropicMessages, "anthropic", "claude-sonnet-4");
        // 源模型未知 => fail-closed 剥离 thinking，绝不裸透传
        let cleaned_unknown_src = sanitize_forked_native_transcript(
            anthropic_transcript.clone(),
            None,
            None,
            Some(&target),
        );
        assert_eq!(cleaned_unknown_src[1]["content"].as_array().unwrap().len(), 1);
        assert_eq!(cleaned_unknown_src[1]["content"][0]["type"], "text");

        // 目标选型未知 => fail-closed 剥离 thinking
        let cleaned_unknown_target = sanitize_forked_native_transcript(
            anthropic_transcript,
            Some("anthropic"),
            Some("claude-sonnet-4"),
            None,
        );
        assert_eq!(cleaned_unknown_target[1]["content"].as_array().unwrap().len(), 1);
        assert_eq!(cleaned_unknown_target[1]["content"][0]["type"], "text");
    }

    #[test]
    fn plan_subagent_session_target_rejects_non_subagent_resume_id() {
        assert!(plan_subagent_session_target(None, None, Some("pa_main"), Some("pa_main"), false).is_err());
        assert!(plan_subagent_session_target(None, None, Some("default"), Some("pa_main"), false).is_err());
        assert!(plan_subagent_session_target(None, None, Some("teammate-1"), Some("pa_main"), false).is_err());
        let ok = plan_subagent_session_target(None, None, Some("subagent-abc"), Some("pa_main"), true).unwrap();
        assert_eq!(ok.session_id, "subagent-abc");
        assert!(ok.resume_existing);
        assert!(ok.worktree_reuse);
        assert!(ok.fork_from_session_id.is_none());
    }

    #[test]
    fn store_validation_enforces_existence_and_workspace_isolation_for_fork_and_resume() {
        let dir = std::env::temp_dir().join(format!("pony-fork-val-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let db_path = dir.join("sessions.db");
        let mut store = pony_storage::session::SessionStore::open_lazy_at(&db_path);
        store.seed_forked_session_prefix(
            "subagent-ws-a",
            Some("ws-a"),
            vec![pony_storage::session::TurnHistoryMessage {
                role: "assistant".to_string(),
                content: "done".to_string(),
                ..pony_storage::session::TurnHistoryMessage::default()
            }],
            vec![json!({"role": "user", "content": "hi"}), json!({"role": "assistant", "content": "done"})],
        );
        let shared = std::sync::RwLock::new(store);

        // resume: 不存在 -> 报错；跨 workspace -> 报错；同 workspace -> 通过
        assert!(validate_resume_target_in_store(Some(&shared), "subagent-missing", Some("ws-a")).is_err());
        assert!(validate_resume_target_in_store(Some(&shared), "subagent-ws-a", Some("ws-b")).is_err());
        assert!(validate_resume_target_in_store(Some(&shared), "subagent-ws-a", Some("ws-a")).is_ok());

        // fork: 显式源会话不存在 -> 报错；跨 workspace -> 报错；同 workspace -> 返回前缀
        assert!(load_validated_fork_context(
            Some(&shared), Some("pa_1"), Some("subagent-missing"), false, Some("ws-a"), None, |h| h
        ).is_err());
        assert!(load_validated_fork_context(
            Some(&shared), Some("pa_1"), Some("subagent-ws-a"), false, Some("ws-b"), None, |h| h
        ).is_err());
        let (ws, hist, native) = load_validated_fork_context(
            Some(&shared), Some("pa_1"), Some("subagent-ws-a"), false, Some("ws-a"), None, |h| h
        ).expect("same ws fork ok");
        assert_eq!(ws.as_deref(), Some("ws-a"));
        assert_eq!(hist.len(), 1);
        assert_eq!(native.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    mod phase3_orchestration_integration_tests {
        use crate::agent::orchestration::*;
        use std::sync::Arc;
        use uuid::Uuid;

        #[test]
        fn settlement_recovery_hint_emitted_only_for_failed_timeout_cancelled_subagents() {
            let mk = |stop: &str, kind: Option<SettlementActorKind>| SubagentSettlementNotice {
                parent_session_id: "pa_hint_test".to_string(),
                subagent_id: "subagent-hint-1".to_string(),
                description: "分析任务".to_string(),
                stop_reason: stop.to_string(),
                output_preview: None,
                error: Some("err".to_string()),
                settled_at_ms: 1,
                actor_kind: kind,
            };
            for reason in ["failed", "timeout", "cancelled"] {
                let line = crate::agent::orchestration::settlement::format_single_settlement_line(&mk(reason, Some(SettlementActorKind::Subagent)));
                assert!(line.contains(r#"fork_from="subagent-hint-1""#), "reason={reason} line={line}");
                assert!(line.contains(r#"resume_subagent_id="subagent-hint-1""#), "reason={reason} line={line}");
            }
            for reason in ["completed", "waiting_approval"] {
                let line = crate::agent::orchestration::settlement::format_single_settlement_line(&mk(reason, Some(SettlementActorKind::Subagent)));
                assert!(!line.contains("resume_subagent_id="), "reason={reason} line={line}");
            }
            for kind in [SettlementActorKind::Job, SettlementActorKind::Teammate] {
                let line = crate::agent::orchestration::settlement::format_single_settlement_line(&mk("failed", Some(kind)));
                assert!(!line.contains("resume_subagent_id="), "kind={kind:?} line={line}");
            }
        }

        #[test]
        fn resume_subagent_updates_record_in_place_and_transitions_failed_to_completed() {
            let parent = format!("pa-resume-dedup-{}", Uuid::new_v4());
            let sub_id = format!("subagent-resume-dedup-{}", Uuid::new_v4());
            register_subagent_run(&sub_id, "first try", Some(&parent));
            finish_subagent_run(&sub_id, SubagentRunStatus::Failed, Some("subagent_timeout"));
            assert_eq!(subagent_run_status(&sub_id), Some(SubagentRunStatus::Failed));

            // 再次以同一 subagent_id 登记（resume 路径）：应原地复用记录而非追加重复项
            register_subagent_run(&sub_id, "resumed try", Some(&parent));
            assert_eq!(subagent_run_status(&sub_id), Some(SubagentRunStatus::Running));
            let same_id_count = list_subagent_runs_for_session(&parent)
                .into_iter()
                .filter(|r| r.session_id == sub_id)
                .count();
            assert_eq!(same_id_count, 1, "resume 不得产生重复的 subagent_runs 记录");

            // 续跑成功后必须转为 Completed 并清空旧错误
            let settled = crate::agent::orchestration::settle_subagent_run_ok(&sub_id, &sub_id, Some("done"));
            assert_eq!(settled.0, SubagentRunStatus::Completed);
            assert_eq!(subagent_run_status(&sub_id), Some(SubagentRunStatus::Completed));
            let rec = list_subagent_runs_for_session(&parent)
                .into_iter()
                .find(|r| r.session_id == sub_id)
                .expect("record exists");
            assert!(rec.error.is_none());
        }

        #[test]
        fn subagent_dispatch_forwards_three_modes_and_enforces_ownership_and_liveness() {
            use std::sync::Mutex;
            #[derive(Default, Clone, Debug)]
            struct Captured {
                session_id: Option<String>,
                fork_from_session_id: Option<String>,
                resume_existing: bool,
                fork_context: bool,
                worktree_reuse: bool,
            }
            struct CaptureEngine {
                last: Arc<Mutex<Option<Captured>>>,
            }
            impl crate::agent::subagent_runtime::SubagentTurnEngine for CaptureEngine {
                fn run_turn(
                    &self,
                    _prompt: &str,
                    _timeout_ms: u64,
                ) -> Result<crate::agent::subagent_runtime::SubagentRunOutcome, String> {
                    unreachable!("expected run_turn_with_request")
                }
                fn run_turn_request(
                    &self,
                    request: &crate::agent::subagent_runtime::SubagentRunRequest<'_>,
                ) -> Result<crate::agent::subagent_runtime::SubagentRunOutcome, String> {
                    *self.last.lock().unwrap() = Some(Captured {
                        session_id: request.session_id.map(str::to_string),
                        fork_from_session_id: request.fork_from_session_id.map(str::to_string),
                        resume_existing: request.resume_existing,
                        fork_context: request.fork_context,
                        worktree_reuse: request.worktree_reuse,
                    });
                    Ok(crate::agent::subagent_runtime::SubagentRunOutcome {
                        final_text: "ok".to_string(),
                        session_id: request.session_id.unwrap_or("subagent-gen").to_string(),
                    })
                }
            }
            let last = Arc::new(Mutex::new(None));
            let scope = Arc::new(crate::agent::subagent_runtime::SubagentRuntimeScope::new(Some(2)));
            scope.set_engine(Arc::new(CaptureEngine { last: Arc::clone(&last) }));
            let _guard = crate::agent::subagent_runtime::enter_active_subagent_scope(scope);
            let parent = format!("pa-3mode-{}", Uuid::new_v4());
            let mk_args = |fork_from: Option<&str>, resume_id: Option<&str>, use_wt: Option<bool>| SubagentArgs {
                description: "mode test".to_string(),
                prompt: "do task".to_string(),
                provider_id: None,
                model_id: None,
                model: None,
                tier: None,
                required_capabilities: None,
                reasoning_effort: None,
                preset: None,
                run_in_background: Some(false),
                fork_from: fork_from.map(str::to_string),
                resume_subagent_id: resume_id.map(str::to_string),
                fork_context: None,
                write_scopes: None,
                allowed_tools: None,
                use_worktree: use_wt,
                timeout_ms: None,
                timeout: None,
                external_agent: None,
                name: None,
                role: None,
            };

            // 1) fork_from="parent"
            let r1 = subagent_in_workspace_with_cancellation(
                mk_args(Some("parent"), None, None), None, None, Some(&parent), None, None
            ).expect("fork parent ok");
            let c1 = last.lock().unwrap().clone().unwrap();
            assert_eq!(c1.fork_from_session_id.as_deref(), Some(parent.as_str()));
            assert!(c1.fork_context);
            assert!(!c1.resume_existing);

            // 2) resume_subagent_id on completed own subagent
            let r2 = subagent_in_workspace_with_cancellation(
                mk_args(None, Some(&r1.subagent_id), Some(true)), None, None, Some(&parent), None, None
            ).expect("resume own ok");
            assert_eq!(r2.subagent_id, r1.subagent_id);
            let c2 = last.lock().unwrap().clone().unwrap();
            assert_eq!(c2.session_id.as_deref(), Some(r1.subagent_id.as_str()));
            assert!(c2.resume_existing);
            assert!(c2.worktree_reuse);
            assert!(c2.fork_from_session_id.is_none());

            // 3) 冲突参数拒绝
            let conflict = subagent_in_workspace_with_cancellation(
                mk_args(Some("parent"), Some(&r1.subagent_id), None), None, None, Some(&parent), None, None
            );
            assert!(conflict.is_err());

            // 4) 跨父会话续跑/分叉子智能体拒绝
            let other_parent = format!("pa-other-{}", Uuid::new_v4());
            assert!(subagent_in_workspace_with_cancellation(
                mk_args(None, Some(&r1.subagent_id), None), None, None, Some(&other_parent), None, None
            ).is_err());
            assert!(subagent_in_workspace_with_cancellation(
                mk_args(Some(&r1.subagent_id), None, None), None, None, Some(&other_parent), None, None
            ).is_err());

            // 5) 运行中子智能体拒绝原地续跑
            let running_id = format!("subagent-running-{}", Uuid::new_v4());
            register_subagent_run(&running_id, "busy", Some(&parent));
            assert!(subagent_in_workspace_with_cancellation(
                mk_args(None, Some(&running_id), None), None, None, Some(&parent), None, None
            ).is_err());
            finish_subagent_run(&running_id, SubagentRunStatus::Completed, None);
        }
    }
}
