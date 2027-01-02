//! `pony web` 领域对齐 RPC 分发模块（Plan / Goal / Jobs / Team / History / Attachments / Provider / Capability / Governance / Diagnostics）。
//!
//! 逐项对齐 `src-tauri/src/commands/*.rs` 的输入输出形状，同时兼容 camelCase 与 snake_case 参数名。

use crate::http_server::{error_response, ServerBody, ServerState};
use crate::web_rpc::{arg_opt, blocking_json, opt_bool, opt_str, opt_u64, req_str, req_typed};
use http::{Response, StatusCode};
use pony_agent_core::agent::config::{ProviderReasoningEffort, ProviderRegistryStore};
use pony_agent_core::agent::control_plane::{
    CapabilityInspectionQuery, CapabilitySourceInspectionQuery, CheckoutHistoryNodeCommand,
    HistoryCheckoutMode, HostControlPlane,
};
use pony_agent_core::agent::frontend_diagnostics::{
    FrontendStallSnapshot, FrontendTraceAppendCommand, FrontendTraceEvent, FrontendTraceQuery,
};
use pony_agent_core::agent::goal::{
    budget_summary_lines, create_goal, get_goal, update_goal, CreateGoalArgs, GetGoalArgs,
    UpdateGoalAction, UpdateGoalArgs,
};
use pony_agent_core::agent::goal_command::execute_goal_command;
use pony_agent_core::agent::jobs::{
    job_kill_scoped, job_output_scoped, JobKillArgs, JobOutputArgs,
};
use pony_agent_core::agent::model_selection::ModelSelection;
use pony_agent_core::agent::orchestration::{
    interrupt_agent_as_for_host, record_subagent_settlement, send_message_in_workspace_for_host,
    task_write_scope_overlap_warnings_for_session, team_task_update_as_for_host,
    InterruptAgentArgs, SendMessageArgs, SubagentSettlementNotice, TeamCaller, TeamTaskAction,
    TeamTaskUpdateArgs,
};
use pony_agent_core::agent::plan_mode::PlanReviewDecision;
use pony_agent_core::agent::provider::{fetch_model_ids, ProviderProtocol};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::Arc;

/// 掩码化服务密钥：明文密钥永不跨越 IPC 边界回传前端（对齐 `src-tauri/src/commands/settings.rs`）。
fn mask_service_api_key(key: &str) -> String {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 8 {
        return "•".repeat(chars.len());
    }
    let prefix: String = chars[..3].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}…{suffix}")
}

/// 分发 29 个领域对齐的 RPC 命令。
pub(crate) async fn dispatch_domain_parity_rpc(
    command: &str,
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
) -> Option<Response<ServerBody>> {
    if let Some(resp) = dispatch_plan_goal_jobs(command, args, state).await {
        return Some(resp);
    }
    if let Some(resp) = dispatch_team_mutations(command, args, state).await {
        return Some(resp);
    }
    if let Some(resp) = dispatch_history_attachment_provider(command, args, state).await {
        return Some(resp);
    }
    dispatch_capability_governance_diagnostics(command, args, state).await
}

async fn dispatch_plan_goal_jobs(
    command: &str,
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
) -> Option<Response<ServerBody>> {
    let plane = Arc::clone(&state.control_plane);
    match command {
        "plan_mode_commit" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(blocking_json(state, move || Ok(plane.plan_mode_commit(&sid))).await)
        }
        "plan_mode_review" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let approved = opt_bool(args, "approved", "approved").unwrap_or(false);
            let decision = if approved {
                PlanReviewDecision::Approve
            } else {
                PlanReviewDecision::KeepPlanning
            };
            Some(blocking_json(state, move || plane.plan_mode_review(&sid, decision)).await)
        }
        "goal_budget_lines" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(
                blocking_json(state, move || {
                    let goal = get_goal(GetGoalArgs {
                        session_id: Some(sid),
                    })?
                    .goal;
                    let Some(goal) = goal else {
                        return Ok(Value::Null);
                    };
                    let (per_input, target) = budget_summary_lines(&goal);
                    Ok(json!({
                        "perInputLine": per_input,
                        "targetBudgetLine": target,
                    }))
                })
                .await,
            )
        }
        "goal_create" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let objective = match req_str(args, "objective", "objective") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let max_goal_rounds = opt_u64(args, "maxGoalRounds", "max_goal_rounds")
                .and_then(|v| u32::try_from(v).ok());
            Some(
                blocking_json(state, move || {
                    create_goal(CreateGoalArgs {
                        session_id: Some(sid),
                        objective,
                        max_goal_rounds,
                    })
                    .map(|r| r.goal)
                })
                .await,
            )
        }
        "goal_update" => Some(handle_goal_update(args, state).await),
        "goal_command" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let cmd_args = arg_opt(args, "args", "args")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            Some(blocking_json(state, move || execute_goal_command(&sid, &cmd_args)).await)
        }
        "job_output" => Some(handle_job_output(args, state).await),
        "job_kill" => Some(handle_job_kill(args, state).await),
        _ => None,
    }
}

async fn handle_goal_update(
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
) -> Response<ServerBody> {
    let sid = match req_str(args, "sessionId", "session_id") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let goal_id = match req_str(args, "goalId", "goal_id") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let Some(revision) = opt_u64(args, "revision", "revision") else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "missing_arg",
            "missing required integer argument 'revision'",
        );
    };
    let action_raw = match req_str(args, "action", "action") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let action = match action_raw.to_ascii_lowercase().as_str() {
        "complete" => UpdateGoalAction::Complete,
        "pause" => UpdateGoalAction::Pause,
        "resume" => UpdateGoalAction::Resume,
        "edit" => UpdateGoalAction::Edit,
        "blocked" => UpdateGoalAction::Blocked,
        other => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_args",
                format!("Unsupported goal action: {other}"),
            );
        }
    };
    let objective = opt_str(args, "objective", "objective");
    let blocked_reason = opt_str(args, "blockedReason", "blocked_reason");
    let max_goal_rounds = opt_u64(args, "maxGoalRounds", "max_goal_rounds")
        .and_then(|v| u32::try_from(v).ok());
    blocking_json(state, move || {
        update_goal(UpdateGoalArgs {
            session_id: Some(sid),
            goal_id,
            revision,
            action,
            objective,
            blocked_reason,
            max_goal_rounds,
        })
        .map(|r| r.goal)
    })
    .await
}

async fn handle_job_output(
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
) -> Response<ServerBody> {
    let Some(sid) = opt_str(args, "sessionId", "session_id") else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "job_not_owned",
            "job_not_owned: missing session_id",
        );
    };
    let job_id = match req_str(args, "jobId", "job_id") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let offset = opt_u64(args, "offset", "offset").and_then(|v| usize::try_from(v).ok());
    blocking_json(state, move || {
        job_output_scoped(
            JobOutputArgs {
                job_id,
                wait: Some(false),
                timeout_ms: None,
                offset,
            },
            Some(&sid),
        )
    })
    .await
}

async fn handle_job_kill(
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
) -> Response<ServerBody> {
    let Some(sid) = opt_str(args, "sessionId", "session_id") else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "job_not_owned",
            "job_not_owned: missing session_id",
        );
    };
    let job_id = match req_str(args, "jobId", "job_id") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let reason = opt_str(args, "reason", "reason");
    blocking_json(state, move || {
        job_kill_scoped(JobKillArgs { job_id, reason }, Some(&sid))
    })
    .await
}

async fn dispatch_team_mutations(
    command: &str,
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
) -> Option<Response<ServerBody>> {
    let plane = Arc::clone(&state.control_plane);
    match command {
        "team_claim_task" => Some(handle_team_task_action(args, state, plane, TeamTaskAction::Claim).await),
        "team_complete_task" => Some(handle_team_task_action(args, state, plane, TeamTaskAction::Complete).await),
        "team_interrupt_agent" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let target = match req_str(args, "target", "target") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let reason = opt_str(args, "reason", "reason");
            Some(
                blocking_json(state, move || {
                    plane.with_team_registry(|| {
                        let caller = TeamCaller::from_session(Some(&sid));
                        interrupt_agent_as_for_host(
                            InterruptAgentArgs { target, reason },
                            &caller,
                            Some(&sid),
                        )
                    })
                })
                .await,
            )
        }
        "team_send_message" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let target = match req_str(args, "target", "target") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let message = match req_str(args, "message", "message") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(
                blocking_json(state, move || {
                    let raw_root = plane.get_workspace_root();
                    let trimmed = raw_root.trim();
                    let workspace_root = (!trimmed.is_empty()).then(|| Path::new(trimmed));
                    plane.with_team_registry(|| {
                        send_message_in_workspace_for_host(
                            SendMessageArgs {
                                target,
                                message,
                                mode: None,
                            },
                            workspace_root,
                            Some(&sid),
                        )
                    })
                })
                .await,
            )
        }
        "team_requeue_settlements" => {
            let sid = opt_str(args, "sessionId", "session_id").unwrap_or_default();
            let notices: Vec<SubagentSettlementNotice> =
                match req_typed(args, "notices", "notices") {
                    Ok(v) => v,
                    Err(r) => return Some(*r),
                };
            Some(
                blocking_json(state, move || {
                    if sid.is_empty() {
                        return Ok(json!({ "requeued": 0usize }));
                    }
                    let requeued = plane.with_team_registry(|| {
                        let mut count = 0usize;
                        for notice in notices {
                            if notice.parent_session_id.trim() != sid {
                                continue;
                            }
                            record_subagent_settlement(notice);
                            count += 1;
                        }
                        count
                    });
                    Ok(json!({ "requeued": requeued }))
                })
                .await,
            )
        }
        _ => None,
    }
}

async fn handle_team_task_action(
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
    plane: Arc<HostControlPlane>,
    action: TeamTaskAction,
) -> Response<ServerBody> {
    let sid = match req_str(args, "sessionId", "session_id") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let task_id = match req_str(args, "taskId", "task_id") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let Some(expected_revision) = opt_u64(args, "expectedRevision", "expected_revision") else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "missing_arg",
            "missing required integer argument 'expectedRevision'",
        );
    };
    let owner = if matches!(action, TeamTaskAction::Claim) {
        match req_str(args, "owner", "owner") {
            Ok(v) => Some(v),
            Err(r) => return *r,
        }
    } else {
        None
    };
    blocking_json(state, move || {
        plane.with_team_registry(|| {
            let caller = TeamCaller::from_session(Some(&sid));
            let host = pony_agent_core::agent::orchestration::host_session_for_caller(Some(&sid));
            let res = team_task_update_as_for_host(
                TeamTaskUpdateArgs {
                    task_id,
                    expected_revision,
                    action,
                    owner,
                    subject: None,
                    description: None,
                    write_scopes: None,
                    blocked_by: None,
                },
                &caller,
                host.as_deref(),
            )?;
            let warnings = task_write_scope_overlap_warnings_for_session(
                &res.write_scopes,
                Some(&res.task_id),
                host.as_deref(),
            );
            Ok(json!({
                "task": res,
                "write_scope_overlap_warnings": warnings,
            }))
        })
    })
    .await
}

async fn dispatch_history_attachment_provider(
    command: &str,
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
) -> Option<Response<ServerBody>> {
    let plane = Arc::clone(&state.control_plane);
    match command {
        "checkout_history_node" => {
            let node_id = match req_str(args, "nodeId", "node_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let mode: HistoryCheckoutMode = match req_typed(args, "mode", "mode") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let cmd = CheckoutHistoryNodeCommand {
                session_id: opt_str(args, "sessionId", "session_id"),
                node_id,
                mode,
                expected_cursor_version: opt_u64(
                    args,
                    "expectedCursorVersion",
                    "expected_cursor_version",
                ),
            };
            Some(blocking_json(state, move || plane.checkout_history_node(cmd)).await)
        }
        "import_attachment" => {
            let name = match req_str(args, "name", "name") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let bytes_b64 = match req_str(args, "bytesB64", "bytes_b64") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let mime_type = match req_str(args, "mimeType", "mime_type") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let workspace_id = opt_str(args, "workspaceId", "workspace_id");
            Some(
                blocking_json(state, move || {
                    plane
                        .import_attachment(
                            &name,
                            &bytes_b64,
                            &mime_type,
                            workspace_id.as_deref(),
                            None,
                            None,
                        )
                        .map(|r| {
                            json!({
                                "path": r.path.display().to_string(),
                                "relativePath": r.relative_path,
                            })
                        })
                })
                .await,
            )
        }
        "load_attachment_image_data_url" => {
            let session_id = opt_str(args, "sessionId", "session_id");
            let relative_path = opt_str(args, "relativePath", "relative_path");
            let asset_id = opt_str(args, "assetId", "asset_id");
            Some(
                blocking_json(state, move || {
                    plane.load_attachment_image_data_url(
                        session_id.as_deref(),
                        relative_path.as_deref(),
                        asset_id.as_deref(),
                    )
                })
                .await,
            )
        }
        "fetch_provider_models" => Some(handle_fetch_provider_models(args, state).await),
        "get_service_api_key" => {
            let service = match req_str(args, "service", "service") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(
                blocking_json(state, move || {
                    let store = ProviderRegistryStore::new();
                    Ok(store
                        .get_service_api_key(&service)
                        .map(|key| mask_service_api_key(&key))
                        .unwrap_or_default())
                })
                .await,
            )
        }
        "set_service_api_key" => {
            let service = match req_str(args, "service", "service") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let key = arg_opt(args, "key", "key")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            Some(
                blocking_json(state, move || {
                    ProviderRegistryStore::new()
                        .set_service_api_key(&service, &key)
                        .map(|()| Value::Null)
                })
                .await,
            )
        }
        "save_delegation_pool" => {
            let models: Vec<String> = match req_typed(args, "models", "models") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(
                blocking_json(state, move || {
                    ProviderRegistryStore::new().set_delegation_pool(models)
                })
                .await,
            )
        }
        "set_session_model_selection" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let provider_id = match req_str(args, "providerId", "provider_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let model_id = match req_str(args, "modelId", "model_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let effort = opt_str(args, "reasoningEffort", "reasoning_effort")
                .and_then(|s| parse_reasoning_effort(&s));
            Some(
                blocking_json(state, move || {
                    plane.model_selection_registry().set_pending(
                        &sid,
                        ModelSelection {
                            provider_id,
                            model_id,
                            reasoning_effort: effort,
                        },
                    );
                    Ok(Value::Null)
                })
                .await,
            )
        }
        _ => None,
    }
}

fn http_url_origin(raw: &str) -> Option<(String, String, u16)> {
    let uri: http::Uri = raw.trim().parse().ok()?;
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host = uri.host()?.to_ascii_lowercase();
    let default_port = if scheme == "https" { 443 } else { 80 };
    let port = uri.port_u16().unwrap_or(default_port);
    Some((scheme, host, port))
}

async fn handle_fetch_provider_models(
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
) -> Response<ServerBody> {
    let protocol: ProviderProtocol = match req_typed(args, "protocol", "protocol") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let base_url = match req_str(args, "baseUrl", "base_url") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let Some(req_origin) = http_url_origin(&base_url) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_args",
            "baseUrl must be a valid http:// or https:// URL",
        );
    };
    let provider_id = opt_str(args, "providerId", "provider_id");
    let explicit_key = opt_str(args, "apiKey", "api_key");
    blocking_json(state, move || {
        let store = ProviderRegistryStore::new();
        let api_key = match explicit_key {
            Some(key) => key,
            None => {
                // 回退使用服务端存储密钥时，强制校验 baseUrl 与已配置 Provider 的 origin 一致，防止密钥外泄。
                let view = store.load_view();
                let allowed = view
                    .providers
                    .iter()
                    .find(|p| Some(p.id.as_str()) == provider_id.as_deref())
                    .is_some_and(|p| {
                        http_url_origin(&p.base_url).as_ref() == Some(&req_origin)
                            || p.endpoints
                                .iter()
                                .any(|ep| http_url_origin(&ep.base_url).as_ref() == Some(&req_origin))
                    });
                if !allowed {
                    return Err(
                        "baseUrl origin does not match configured provider endpoint".to_string(),
                    );
                }
                store
                    .provider_api_key(provider_id.as_deref())
                    .ok_or_else(|| "缺少 API Key".to_string())?
            }
        };
        let auth_hint = store.provider_endpoint_auth(provider_id.as_deref(), &protocol);
        fetch_model_ids(&protocol, &base_url, &auth_hint, &api_key)
    })
    .await
}

fn parse_reasoning_effort(raw: &str) -> Option<ProviderReasoningEffort> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Some(ProviderReasoningEffort::Low),
        "medium" => Some(ProviderReasoningEffort::Medium),
        "high" => Some(ProviderReasoningEffort::High),
        "max" => Some(ProviderReasoningEffort::Max),
        _ => None,
    }
}

async fn dispatch_capability_governance_diagnostics(
    command: &str,
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
) -> Option<Response<ServerBody>> {
    let plane = Arc::clone(&state.control_plane);
    match command {
        "inspect_capability" => {
            let capability_id = match req_str(args, "capabilityId", "capability_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(
                blocking_json(state, move || {
                    Ok(plane.inspect_capability(CapabilityInspectionQuery { capability_id }))
                })
                .await,
            )
        }
        "inspect_capability_source" => {
            let source_id = match req_str(args, "sourceId", "source_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(
                blocking_json(state, move || {
                    Ok(plane.inspect_capability_source(CapabilitySourceInspectionQuery {
                        source_id,
                    }))
                })
                .await,
            )
        }
        "usage_governance_summary" => {
            let session_id = opt_str(args, "sessionId", "session_id");
            Some(blocking_json(state, move || Ok(plane.usage_governance_summary(session_id))).await)
        }
        "append_frontend_trace_events" => {
            let events: Vec<FrontendTraceEvent> = match req_typed(args, "events", "events") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let stall_snapshots: Vec<FrontendStallSnapshot> =
                match arg_opt(args, "stallSnapshots", "stall_snapshots") {
                    Some(v) => match serde_json::from_value(v.clone()) {
                        Ok(parsed) => parsed,
                        Err(err) => {
                            return Some(error_response(
                                StatusCode::BAD_REQUEST,
                                "invalid_args",
                                format!("invalid argument 'stallSnapshots': {err}"),
                            ));
                        }
                    },
                    None => Vec::new(),
                };
            Some(
                blocking_json(state, move || {
                    plane
                        .append_frontend_trace_events(FrontendTraceAppendCommand {
                            events,
                            stall_snapshots,
                        })
                        .map(|()| Value::Null)
                })
                .await,
            )
        }
        "query_frontend_trace_window" => {
            let query = parse_frontend_trace_query(args, true);
            Some(blocking_json(state, move || plane.query_frontend_trace_window(query)).await)
        }
        "query_frontend_stall_snapshots" => {
            let query = parse_frontend_trace_query(args, false);
            Some(blocking_json(state, move || plane.query_frontend_stall_snapshots(query)).await)
        }
        "export_frontend_trace_json" => {
            let query = parse_frontend_trace_query(args, false);
            Some(blocking_json(state, move || plane.export_frontend_trace_json(query)).await)
        }
        "export_frontend_trace_chrome_trace" => {
            let query = parse_frontend_trace_query(args, false);
            Some(
                blocking_json(state, move || {
                    plane.export_frontend_trace_chrome_trace(query)
                })
                .await,
            )
        }
        _ => None,
    }
}

fn parse_frontend_trace_query(args: &Map<String, Value>, include_cursor: bool) -> FrontendTraceQuery {
    FrontendTraceQuery {
        session_id: opt_str(args, "sessionId", "session_id"),
        turn_id: opt_str(args, "turnId", "turn_id"),
        from_wall_ms: arg_opt(args, "fromWallMs", "from_wall_ms").and_then(Value::as_i64),
        to_wall_ms: arg_opt(args, "toWallMs", "to_wall_ms").and_then(Value::as_i64),
        limit: opt_u64(args, "limit", "limit").and_then(|v| u32::try_from(v).ok()),
        cursor: if include_cursor {
            opt_str(args, "cursor", "cursor")
        } else {
            None
        },
    }
}
