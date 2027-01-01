//! 外部 ACP Agent 在 Subagent 与 Agent Teams（Host-Driven 模式）下的统一执行原语。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use pony_protocol::acp_protocol::LoadSessionRequest;
use pony_protocol::budget::CancellationToken;

use crate::acp::config::{resolve_agent, resolve_mcp_servers_in};
use crate::acp::protocol::ContentBlock;
use crate::acp::registry::{ActiveDelegateGuard, DelegateRegistration};
use crate::acp::session::AcpAgentSession;
use crate::acp::transport::AcpTransportError;
use crate::acp::ACP_DEFAULT_TURN_BUDGET;
use crate::agent::orchestration_registry::active_team_registry;
use crate::agent::subagent_runtime::GitWorktreeLease;
use crate::agent::turn_flow::NoopTurnEventSink;

use super::{
    classify_subagent_stop_reason, emit_teammate_settlement, finish_subagent_run_with_output,
    register_subagent_run, resolve_delegated_timeout_ms, send_message, set_subagent_run_model,
    set_teammate_error, set_teammate_status, settle_background_subagent, settle_subagent_run_ok,
    take_interrupted, teammate_host_session, teammate_session_id, teammate_use_worktree,
    truncate_preview, MessageDeliveryMode, SendMessageArgs, SubagentResult, SubagentRunStatus,
    TeammateCancelGuard, TeammateStatus, DEFAULT_SUBAGENT_TURN_TIMEOUT_MS, LEAD_TARGET,
    SUBAGENT_OUTPUT_PREVIEW_MAX_CHARS,
};

fn normalize_non_empty(raw: Option<String>) -> Option<String> {
    raw.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn has_non_empty(raw: Option<&str>) -> bool {
    raw.map(str::trim).is_some_and(|v| !v.is_empty())
}

pub(super) fn set_teammate_external_agent(target: &str, agent: Option<String>) {
    let team_reg = active_team_registry();
    let mut lock = team_reg.teammate_external_agents();
    match normalize_non_empty(agent) {
        Some(value) => {
            lock.get_or_insert_with(HashMap::new)
                .insert(target.to_string(), value);
        }
        None => {
            if let Some(map) = lock.as_mut() {
                map.remove(target);
            }
        }
    }
}

pub(super) fn teammate_external_agent(target: &str) -> Option<String> {
    let team_reg = active_team_registry();
    let result = team_reg
        .teammate_external_agents()
        .as_ref()
        .and_then(|map| map.get(target).cloned());
    result
}

pub(super) fn set_teammate_external_session(target: &str, session_id: Option<String>) {
    let team_reg = active_team_registry();
    let mut lock = team_reg.teammate_external_sessions();
    match normalize_non_empty(session_id) {
        Some(value) => {
            lock.get_or_insert_with(HashMap::new)
                .insert(target.to_string(), value);
        }
        None => {
            if let Some(map) = lock.as_mut() {
                map.remove(target);
            }
        }
    }
}

pub(super) fn teammate_external_session(target: &str) -> Option<String> {
    let team_reg = active_team_registry();
    let result = team_reg
        .teammate_external_sessions()
        .as_ref()
        .and_then(|map| map.get(target).cloned());
    result
}

pub(super) fn set_teammate_external_last_reply(target: &str, reply: Option<String>) {
    let team_reg = active_team_registry();
    let mut lock = team_reg.teammate_external_last_replies();
    match normalize_non_empty(reply) {
        Some(value) => {
            lock.get_or_insert_with(HashMap::new)
                .insert(target.to_string(), value);
        }
        None => {
            if let Some(map) = lock.as_mut() {
                map.remove(target);
            }
        }
    }
}

pub(super) fn teammate_external_last_reply(target: &str) -> Option<String> {
    let team_reg = active_team_registry();
    let result = team_reg
        .teammate_external_last_replies()
        .as_ref()
        .and_then(|map| map.get(target).cloned());
    result
}

#[expect(
    clippy::too_many_arguments,
    reason = "validates all mutually exclusive caller fields against external_agent in one place"
)]
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "validates caller fork_context flag alongside optional string fields"
)]
pub(super) fn validate_external_agent_args(
    external_agent: Option<&str>,
    provider_id: Option<&str>,
    model_id: Option<&str>,
    model: Option<&str>,
    tier: Option<&str>,
    fork_from: Option<&str>,
    fork_context: bool,
    resume_subagent_id: Option<&str>,
    context: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(ext_id) = external_agent.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if has_non_empty(provider_id)
        || has_non_empty(model_id)
        || has_non_empty(model)
        || has_non_empty(tier)
    {
        return Err(
            "invalid_arguments: external_agent cannot be combined with provider_id, model_id, model, or tier"
                .to_string(),
        );
    }
    let is_fork_context = context
        .map(str::trim)
        .is_some_and(|c| c.eq_ignore_ascii_case("fork"));
    if has_non_empty(fork_from) || fork_context || is_fork_context || has_non_empty(resume_subagent_id) {
        return Err(
            "invalid_arguments: external_agent cannot be combined with fork_from, fork_context, context=fork, or resume_subagent_id"
                .to_string(),
        );
    }
    resolve_agent(ext_id).map_err(|err| format!("{}: {}", err.code(), err))?;
    Ok(Some(ext_id.to_string()))
}

pub(super) struct ExternalAcpTurnOutcome {
    pub session_id: String,
    pub final_text: String,
    #[expect(dead_code, reason = "worktree_path retained for future telemetry/handoff")]
    pub worktree_path: Option<PathBuf>,
    pub cancelled: bool,
}

#[expect(
    clippy::too_many_arguments,
    reason = "unified external ACP turn entry shared by subagent and teammate runners"
)]
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "explicit worktree and reuse switches for subagent vs teammate ACP turns"
)]
pub(super) fn run_external_acp_turn(
    agent_id: &str,
    prompt: &str,
    workspace_root: Option<&Path>,
    use_worktree: bool,
    worktree_lease_id: &str,
    worktree_reuse: bool,
    resume_session_id: Option<&str>,
    fallback_prior_summary: Option<&str>,
    timeout_ms: u64,
    cancellation: Option<&Arc<CancellationToken>>,
    host_session_id: Option<String>,
    description: Option<String>,
) -> Result<ExternalAcpTurnOutcome, String> {
    let spec = resolve_agent(agent_id).map_err(|err| format!("{}: {}", err.code(), err))?;
    let base_cwd = match workspace_root {
        Some(path) => path.to_path_buf(),
        None => std::env::current_dir().map_err(|err| format!("cwd_unavailable: {err}"))?,
    };

    // 保持 worktree 租约在函数作用域内；仅在 spawn/load_session 成功并执行完本轮后才 keep()，
    // 避免早期失败（二进制缺失、握手失败、load_session 报错）泄漏空 worktree。
    let mut worktree_lease = if use_worktree {
        let lease = if worktree_reuse {
            GitWorktreeLease::acquire_or_create(&base_cwd, worktree_lease_id)?
        } else {
            GitWorktreeLease::create(&base_cwd, worktree_lease_id)?
        };
        Some(lease)
    } else {
        None
    };
    let (effective_cwd, worktree_path) = match worktree_lease.as_ref() {
        Some(lease) => {
            let path = lease.worktree_path().to_path_buf();
            (path.clone(), Some(path))
        }
        None => (base_cwd, None),
    };

    let mcp_servers = resolve_mcp_servers_in(&spec, &effective_cwd)
        .map_err(|err| format!("{}: {}", err.code(), err))?;

    let trimmed_resume = resume_session_id
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut effective_prompt = prompt.to_string();
    // 恢复既有会话时先 connect（不发 session/new，避免在外部 agent 残留孤儿会话），
    // 仅在 session/load 返回 -32601 Unsupported 时降级调用 open_new_session 并携带摘要。
    let mut session = if let Some(prev_sid) = trimmed_resume {
        let mut session =
            AcpAgentSession::connect_with_full_options(&spec, &effective_cwd, None, None, None)
                .map_err(|err| format!("{}: {}", err.code(), err))?;
        let req = LoadSessionRequest {
            cwd: effective_cwd.display().to_string(),
            session_id: prev_sid.to_string(),
            mcp_servers: mcp_servers.clone(),
            additional_directories: None,
            meta: None,
        };
        match session.load_session(req) {
            Ok(_) => session,
            Err(AcpTransportError::Unsupported(_)) => {
                if let Err(err) = session.open_new_session(&effective_cwd, mcp_servers, &[]) {
                    session.close();
                    return Err(format!("{}: {}", err.code(), err));
                }
                if let Some(summary) = fallback_prior_summary
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    effective_prompt = format!(
                        "[Note: previous ACP session could not be resumed because session/load is unsupported (-32601). Continuing in a fresh session. Prior turn summary:]\n{summary}\n\n{effective_prompt}"
                    );
                }
                session
            }
            Err(err) => {
                session.close();
                return Err(format!("{}: {}", err.code(), err));
            }
        }
    } else {
        AcpAgentSession::spawn_with_full_options(
            &spec,
            &effective_cwd,
            mcp_servers,
            None,
            None,
            None,
        )
        .map_err(|err| format!("{}: {}", err.code(), err))?
    };

    let default_budget_ms = u64::try_from(ACP_DEFAULT_TURN_BUDGET.as_millis()).unwrap_or(u64::MAX);
    let budget_ms = if timeout_ms > 0 {
        timeout_ms
    } else {
        default_budget_ms
    };
    session.set_turn_budget(Duration::from_millis(budget_ms));
    if let Some(token) = cancellation {
        session.set_cancellation_token(Arc::clone(token));
    }

    let _delegate_guard = ActiveDelegateGuard::register_with_description(
        DelegateRegistration {
            agent_id: spec.id,
            acp_session_id: session.session_id().to_string(),
            host_session_id,
            cwd: effective_cwd.display().to_string(),
        },
        description,
    );

    let result = session.prompt(
        vec![ContentBlock::Text {
            text: effective_prompt,
        }],
        &NoopTurnEventSink,
    );
    let ext_sid = session.session_id().to_string();
    session.close();

    if result.status == "aborted" || cancellation.is_some_and(|t| t.is_cancelled()) {
        if worktree_reuse {
            if let Some(ref mut lease) = worktree_lease {
                lease.keep();
            }
        }
        return Ok(ExternalAcpTurnOutcome {
            session_id: ext_sid,
            final_text: String::new(),
            worktree_path,
            cancelled: true,
        });
    }

    if result.status == "ok" {
        if let Some(ref mut lease) = worktree_lease {
            lease.keep();
        }
        let final_text = serde_json::from_str::<serde_json::Value>(&result.output)
            .ok()
            .and_then(|v| v["finalText"].as_str().map(str::to_string))
            .unwrap_or(result.output);
        return Ok(ExternalAcpTurnOutcome {
            session_id: ext_sid,
            final_text,
            worktree_path,
            cancelled: false,
        });
    }

    let err_msg = serde_json::from_str::<serde_json::Value>(&result.output)
        .ok()
        .and_then(|v| {
            let code = v["error"]["code"].as_str();
            let message = v["error"]["message"].as_str();
            match (code, message) {
                (Some(c), Some(m)) => Some(format!("{c}: {m}")),
                (Some(c), None) => Some(c.to_string()),
                (None, Some(m)) => Some(m.to_string()),
                (None, None) => None,
            }
        })
        .unwrap_or(result.output);
    Err(err_msg)
}

#[expect(
    clippy::too_many_arguments,
    reason = "delegated subagent dispatch extracted from orchestration.rs for file-size hygiene"
)]
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "forwards caller background, worktree, and reuse switches to external ACP runner"
)]
pub(super) fn dispatch_external_subagent(
    ext_agent_id: String,
    subagent_id: String,
    prompt: String,
    description: String,
    run_in_background: bool,
    use_worktree: bool,
    worktree_reuse: bool,
    timeout: Option<&str>,
    timeout_ms: Option<u64>,
    preset_id: Option<String>,
    workspace_root: Option<&Path>,
    parent_session_id: Option<&str>,
    parent_cancellation: Option<&Arc<CancellationToken>>,
) -> Result<SubagentResult, String> {
    let resolved_model = Some(format!("acp:{ext_agent_id}"));
    let effective_timeout_ms = resolve_delegated_timeout_ms(timeout, timeout_ms)?;
    register_subagent_run(&subagent_id, &description, parent_session_id);
    set_subagent_run_model(&subagent_id, resolved_model.as_deref());
    if let Some(pid) = preset_id {
        if let Some(runs) = active_team_registry().subagent_runs().as_mut() {
            if let Some(r) = runs.iter_mut().find(|r| r.session_id == subagent_id) {
                r.preset_id = Some(pid);
            }
        }
    }
    let host_session_owned = parent_session_id.map(str::to_string);
    if run_in_background {
        let bg_id = subagent_id.clone();
        let bg_root = workspace_root.map(Path::to_path_buf);
        let bg_parent_session_id = host_session_owned;
        let bg_cancellation = parent_cancellation.cloned();
        let bg_description = description;
        let inherited_isolation = crate::agent::runtime_isolation::active_isolation_scope();
        let inherited_team = active_team_registry();
        let inherited_scope = crate::agent::subagent_runtime::active_subagent_scope();
        let inherited_depth = crate::agent::subagent_runtime::current_subagent_depth();
        std::thread::spawn(move || {
            let run_body = move || {
                let _scope_ctx = inherited_scope
                    .map(crate::agent::subagent_runtime::enter_active_subagent_scope);
                let _depth_ctx =
                    crate::agent::subagent_runtime::enter_subagent_depth(inherited_depth);
                let result = run_external_acp_turn(
                    &ext_agent_id,
                    &prompt,
                    bg_root.as_deref(),
                    use_worktree,
                    &bg_id,
                    worktree_reuse,
                    None,
                    None,
                    effective_timeout_ms,
                    bg_cancellation.as_ref(),
                    bg_parent_session_id.clone(),
                    Some(bg_description.clone()),
                )
                .and_then(|outcome| {
                    if outcome.cancelled {
                        Err("subagent_cancelled".to_string())
                    } else {
                        Ok(crate::agent::subagent_runtime::SubagentRunOutcome {
                            session_id: bg_id.clone(),
                            final_text: outcome.final_text,
                        })
                    }
                });
                settle_background_subagent(
                    &bg_id,
                    bg_parent_session_id.as_deref(),
                    &bg_description,
                    result,
                );
            };
            if let Some(iso) = inherited_isolation {
                iso.enter_arc(run_body);
            } else {
                crate::agent::orchestration_registry::with_team_registry(inherited_team, run_body);
            }
        });
        return Ok(SubagentResult {
            subagent_id,
            status: "running".to_string(),
            output: None,
            resolved_model,
            resolved_tier: None,
            reasoning_effort: None,
            fallback_reason: None,
        });
    }
    match run_external_acp_turn(
        &ext_agent_id,
        &prompt,
        workspace_root,
        use_worktree,
        &subagent_id,
        worktree_reuse,
        None,
        None,
        effective_timeout_ms,
        parent_cancellation,
        host_session_owned,
        Some(description),
    ) {
        Ok(outcome) if outcome.cancelled => {
            finish_subagent_run_with_output(
                &subagent_id,
                SubagentRunStatus::Failed,
                Some("subagent_cancelled"),
                None,
            );
            Err("subagent_cancelled".to_string())
        }
        Ok(outcome) => {
            let preview = truncate_preview(&outcome.final_text, SUBAGENT_OUTPUT_PREVIEW_MAX_CHARS);
            let (_final_status, status_label, _existing_error) =
                settle_subagent_run_ok(&subagent_id, &subagent_id, preview.as_deref());
            Ok(SubagentResult {
                subagent_id,
                status: status_label.to_string(),
                output: Some(outcome.final_text),
                resolved_model,
                resolved_tier: None,
                reasoning_effort: None,
                fallback_reason: None,
            })
        }
        Err(err) => {
            finish_subagent_run_with_output(
                &subagent_id,
                SubagentRunStatus::Failed,
                Some(err.as_str()),
                None,
            );
            Err(err)
        }
    }
}

pub(super) fn execute_teammate_turn_with_external_agent(
    agent_id: &str,
    target: &str,
    workspace_root: Option<&Path>,
    combined_prompt: &str,
) -> Result<Option<String>, String> {
    let cancel_guard = TeammateCancelGuard::register(target);
    let lease_id = teammate_session_id(target).unwrap_or_else(|| format!("teammate-{target}"));
    let use_worktree = teammate_use_worktree(target);
    let resume_sid = teammate_external_session(target);
    let prior_summary = teammate_external_last_reply(target);
    let host_sid = teammate_host_session(target);

    match run_external_acp_turn(
        agent_id,
        combined_prompt,
        workspace_root,
        use_worktree,
        &lease_id,
        true,
        resume_sid.as_deref(),
        prior_summary.as_deref(),
        DEFAULT_SUBAGENT_TURN_TIMEOUT_MS,
        Some(&cancel_guard.token),
        host_sid,
        Some(format!("teammate:{target}")),
    ) {
        Ok(outcome) => {
            if outcome.cancelled || cancel_guard.token.is_cancelled() || take_interrupted(target) {
                set_teammate_status(target, TeammateStatus::Interrupted);
                return Ok(None);
            }
            set_teammate_external_session(target, Some(outcome.session_id));
            set_teammate_external_last_reply(
                target,
                truncate_preview(&outcome.final_text, SUBAGENT_OUTPUT_PREVIEW_MAX_CHARS),
            );
            Ok(Some(outcome.final_text))
        }
        Err(err) => {
            if cancel_guard.token.is_cancelled() || take_interrupted(target) {
                set_teammate_status(target, TeammateStatus::Interrupted);
                return Ok(None);
            }
            set_teammate_status(target, TeammateStatus::Failed);
            set_teammate_error(target, Some(err.clone()));
            if target != LEAD_TARGET {
                let _ = send_message(SendMessageArgs {
                    target: LEAD_TARGET.to_string(),
                    message: format!("Teammate '{target}' turn failed (not requeued): {err}"),
                    mode: Some(MessageDeliveryMode::Queue),
                });
                emit_teammate_settlement(
                    target,
                    classify_subagent_stop_reason(Some(&err)),
                    None,
                    Some(err.clone()),
                );
            }
            Err(err)
        }
    }
}
