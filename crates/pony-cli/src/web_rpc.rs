//! `pony web` 前端统一 RPC 桥接模块（`POST /v1/rpc/:command`）。
//!
//! 将现有 Tauri Vue 3 前端的 `safeInvoke(command, args)` 映射到本机 `HostControlPlane`：
//! - **Tier A**：核心运行时、会话、历史、审批/Ask、Team、Workspace、设置、模型、能力、Goal/Plan/Jobs；
//! - **Tier B**：Web 端平滑默认值（版本、平台、更新检测、窗口/托盘状态、PonySentry 容错）；
//! - **Tier C**：桌面专属命令（`open_url`、原生弹窗、窗口控制、Updater）显式返回 `501 unsupported_in_web`；
//! - 其余未登记命令 fail-closed 返回 `404 unknown_rpc_command`。

use crate::http_server::{
    error_response, is_valid_identifier, json_response, read_json_body_with_timeout, run_blocking,
    ServerBody, ServerState,
};
use crate::web_auth::AuthPrincipal;
use http::{Request, Response, StatusCode};
use hyper::body::Incoming;
use pony_agent_core::agent::app_settings::{AppSettings, AppSettingsStore};
use pony_agent_core::agent::config::{ProviderRegistryStore, ProviderRegistryView};
use pony_agent_core::agent::control_plane::CapabilityListQuery;
use pony_agent_core::agent::control_plane::{
    ContinueGraphRunCommand, DeleteSessionCommand, FailTurnForWatchdogCommand, HistoryGraphQuery,
    HostControlPlane, HostInspectionQuery, ResumeGraphRunCommand, RetrievedContextQuery,
    RunTurnCommand, SessionRuntimeViewQuery, StartGraphRunCommand, SteerTurnCommand,
    StopGraphRunCommand, StopTurnCommand,
};
use pony_agent_core::agent::runtime::TurnInput;
use pony_agent_core::agent::{
    goal, history_agents, jobs, orchestration, plan_mode, session, todo, tools,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::sync::Arc;

/// 管理类/高危宿主机变更 RPC（禁止 `Device` 令牌调用，须具备 `can_manage_devices()` 权限）。
const ADMIN_ONLY_COMMANDS: &[&str] = &[
    "save_app_settings",
    "load_provider_registry",
    "save_provider_registry",
    "authorize_path",
    "revoke_authorization",
    "workspace_create",
    "workspace_rename",
    "workspace_delete",
    "delete_session",
    "get_service_api_key",
    "set_service_api_key",
    "save_delegation_pool",
    "fetch_provider_models",
    "collaboration_mode_set",
    "job_kill",
    "team_interrupt_agent",
    "import_attachment",
    "export_frontend_trace_json",
    "export_frontend_trace_chrome_trace",
];

/// Tier C：仅 Tauri 原生桌面支持的命令（Web 模式返回 `501 unsupported_in_web`）。
const DESKTOP_ONLY_COMMANDS: &[&str] = &[
    "open_url",
    "fetch_latest_release_manifest",
    "plugin:updater|check",
    "plugin:updater|download_and_install",
    "plugin:process|restart",
    "plugin:dialog|open",
    "plugin:dialog|save",
    "plugin:shell|open",
    "plugin:window|minimize",
    "plugin:window|toggle_maximize",
    "plugin:window|close",
    "plugin:window|start_dragging",
    "acp_delegate_start",
    "acp_delegate_cancel",
];

/// `POST /v1/rpc/:command` 统一入口（调用前已通过 `WebAuthState::authenticate_request` 鉴权）。
pub(crate) async fn handle_rpc(
    principal: &AuthPrincipal,
    req: Request<Incoming>,
    command: &str,
    state: &Arc<ServerState>,
) -> Response<ServerBody> {
    if let Some(err_resp) = precheck_rpc_command(principal, command) {
        return err_resp;
    }

    let raw_body: Value =
        match read_json_body_with_timeout(req, state.max_body_bytes, state.body_read_timeout).await
        {
            Ok(v) => v,
            Err(resp) => return resp,
        };
    let args = match raw_body {
        Value::Object(map) => map,
        Value::Null => Map::new(),
        _ => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_args",
                "rpc request body must be a JSON object",
            );
        }
    };

    dispatch_authorized_rpc(command, &args, state).await
}

/// 供 WebSocket `{"type":"rpc"}` 复用与 HTTP 完全一致的鉴权、路径隔离与命令分发逻辑。
pub(crate) async fn execute_rpc_for_ws(
    principal: &AuthPrincipal,
    command: &str,
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
) -> Result<Value, (String, String)> {
    let resp = match precheck_rpc_command(principal, command) {
        Some(err_resp) => err_resp,
        None => dispatch_authorized_rpc(command, args, state).await,
    };
    let status = resp.status();
    let parsed: Value = match resp.into_body() {
        ServerBody::Static(Some(bytes)) => serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        _ => Value::Null,
    };
    if status.is_success() {
        return Ok(parsed);
    }
    let code = parsed
        .pointer("/error/code")
        .and_then(Value::as_str)
        .unwrap_or("rpc_error")
        .to_string();
    let message = parsed
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("rpc request failed")
        .to_string();
    Err((code, message))
}

fn precheck_rpc_command(principal: &AuthPrincipal, command: &str) -> Option<Response<ServerBody>> {
    if !is_valid_identifier(command) {
        return Some(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_command",
            "invalid rpc command name",
        ));
    }
    if ADMIN_ONLY_COMMANDS.contains(&command) && !principal.can_manage_devices() {
        return Some(error_response(
            StatusCode::FORBIDDEN,
            "forbidden_principal",
            "device tokens cannot invoke host-administration RPC commands",
        ));
    }
    if DESKTOP_ONLY_COMMANDS.contains(&command) {
        return Some(json_response(
            StatusCode::NOT_IMPLEMENTED,
            &json!({
                "error": {
                    "code": "unsupported_in_web",
                    "message": format!("command '{command}' is only supported in native desktop mode"),
                    "command": command,
                }
            }),
        ));
    }
    None
}

async fn dispatch_authorized_rpc(
    command: &str,
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
) -> Response<ServerBody> {
    if let Some(resp) = try_dispatch_web_defaults(command) {
        return resp;
    }
    if let Some(resp) = dispatch_session_rpc(command, args, state).await {
        return resp;
    }
    if let Some(resp) = dispatch_turn_and_ask_rpc(command, args, state).await {
        return resp;
    }
    if let Some(resp) =
        crate::web_rpc_stream::dispatch_stream_and_ask_rpc(command, args, state).await
    {
        return resp;
    }
    if let Some(resp) = dispatch_workspace_and_settings_rpc(command, args, state).await {
        return resp;
    }
    if let Some(resp) = dispatch_team_and_meta_rpc(command, args, state).await {
        return resp;
    }
    if let Some(resp) =
        crate::web_rpc_domain::dispatch_domain_parity_rpc(command, args, state).await
    {
        return resp;
    }

    error_response(
        StatusCode::NOT_FOUND,
        "unknown_rpc_command",
        "unknown rpc command",
    )
}

fn try_dispatch_web_defaults(command: &str) -> Option<Response<ServerBody>> {
    match command {
        "ponysentry_capture" => Some(json_response(StatusCode::OK, &Value::Null)),
        "get_app_version" => Some(json_response(
            StatusCode::OK,
            &json!({ "version": env!("CARGO_PKG_VERSION"), "runtime": "web" }),
        )),
        "get_platform" => Some(json_response(
            StatusCode::OK,
            &json!({
                "platform": "web",
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
            }),
        )),
        "check_for_updates" => Some(json_response(
            StatusCode::OK,
            &json!({
                "available": false,
                "currentVersion": env!("CARGO_PKG_VERSION"),
                "reason": "web_mode",
            }),
        )),
        "get_window_state" => Some(json_response(
            StatusCode::OK,
            &json!({
                "maximized": false,
                "minimized": false,
                "fullscreen": false,
                "focused": true,
                "visible": true,
            }),
        )),
        "get_tray_state" => Some(json_response(
            StatusCode::OK,
            &json!({ "supported": false, "visible": false }),
        )),
        "list_installed_plugins" | "list_plugin_ui_slots" | "acp_list_agents" => {
            Some(json_response(StatusCode::OK, &json!([])))
        }
        _ => None,
    }
}

async fn dispatch_session_rpc(
    command: &str,
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
) -> Option<Response<ServerBody>> {
    let plane = Arc::clone(&state.control_plane);
    match command {
        "list_sessions" => Some(
            blocking_json(state, move || {
                let list: Vec<_> = plane
                    .list_sessions()
                    .into_iter()
                    .filter(|s| session::is_main_session_id(&s.conversation_id))
                    .collect();
                Ok(list)
            })
            .await,
        ),
        "get_agent_state" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(blocking_json(state, move || Ok(plane.get_agent_state(&sid))).await)
        }
        "session_rename" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let title = match req_str(args, "title", "title") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(
                blocking_json(state, move || {
                    plane.rename_session(&sid, &title).map(|()| Value::Null)
                })
                .await,
            )
        }
        "session_archive" | "session_unarchive" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let archive = command == "session_archive";
            Some(
                blocking_json(state, move || {
                    let res = if archive {
                        plane.archive_session(&sid)
                    } else {
                        plane.unarchive_session(&sid)
                    };
                    res.map(|()| Value::Null)
                })
                .await,
            )
        }
        "delete_session" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(
                blocking_json(state, move || {
                    Ok(plane.delete_session(DeleteSessionCommand { session_id: sid }))
                })
                .await,
            )
        }
        "compact_session" => {
            let sid = opt_str(args, "sessionId", "session_id");
            let force = opt_bool(args, "force", "force").unwrap_or(true);
            Some(blocking_json(state, move || plane.compact_session(sid.as_deref(), force)).await)
        }
        "load_session_runtime_view" => {
            let query = SessionRuntimeViewQuery {
                turn_id: opt_str(args, "turnId", "turn_id"),
                session_id: opt_str(args, "sessionId", "session_id"),
                node_id: opt_str(args, "nodeId", "node_id"),
                run_id: opt_str(args, "runId", "run_id"),
            };
            Some(blocking_json(state, move || Ok(plane.load_session_runtime_view(query))).await)
        }
        "load_history_graph" => {
            let sid = opt_str(args, "sessionId", "session_id");
            Some(
                blocking_json(state, move || {
                    Ok(plane.load_history_graph(HistoryGraphQuery { session_id: sid }))
                })
                .await,
            )
        }
        "load_retrieved_context" => {
            let query = RetrievedContextQuery {
                turn_id: opt_str(args, "turnId", "turn_id"),
                session_id: opt_str(args, "sessionId", "session_id"),
                node_id: opt_str(args, "nodeId", "node_id"),
                run_id: opt_str(args, "runId", "run_id"),
            };
            Some(blocking_json(state, move || Ok(plane.load_retrieved_context(query))).await)
        }
        _ => None,
    }
}

async fn dispatch_turn_and_ask_rpc(
    command: &str,
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
) -> Option<Response<ServerBody>> {
    let plane = Arc::clone(&state.control_plane);
    match command {
        "run_turn" => {
            let input: TurnInput = match req_typed(args, "input", "input") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(blocking_json(state, move || Ok(plane.run_turn(RunTurnCommand { input }))).await)
        }
        "start_graph_run" => {
            let goal_str = match req_str(args, "goal", "goal") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let input: TurnInput = match req_typed(args, "input", "input") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let run_id = opt_str(args, "runId", "run_id");
            Some(
                blocking_json(state, move || {
                    plane.start_graph_run(StartGraphRunCommand {
                        run_id,
                        goal: goal_str,
                        input,
                    })
                })
                .await,
            )
        }
        "continue_graph_run" | "resume_graph_run" => {
            let run_id = match req_str(args, "runId", "run_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let input: TurnInput = match req_typed(args, "input", "input") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let is_continue = command == "continue_graph_run";
            Some(
                blocking_json(state, move || {
                    if is_continue {
                        plane.continue_graph_run(ContinueGraphRunCommand { run_id, input })
                    } else {
                        plane.resume_graph_run(ResumeGraphRunCommand { run_id, input })
                    }
                })
                .await,
            )
        }
        "stop_turn" => {
            let turn_id = match req_str(args, "turnId", "turn_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let stop_reason = opt_str(args, "stopReason", "stop_reason")
                .as_deref()
                .and_then(|wire| wire.parse::<pony_agent_core::agent::stop_escalation::StopReason>().ok());
            Some(
                blocking_json(state, move || {
                    Ok(plane.stop_turn(StopTurnCommand {
                        turn_id,
                        stop_reason,
                    }))
                })
                .await,
            )
        }
        "steer_turn" => {
            let turn_id = match req_str(args, "turnId", "turn_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let message = match req_str(args, "message", "message") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(
                blocking_json(state, move || {
                    Ok(plane.steer_turn(SteerTurnCommand { turn_id, message }))
                })
                .await,
            )
        }
        "stop_graph_run" => {
            let run_id = match req_str(args, "runId", "run_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(
                blocking_json(state, move || {
                    plane.stop_graph_run(StopGraphRunCommand { run_id })
                })
                .await,
            )
        }
        "fail_turn_for_watchdog" => {
            let turn_id = match req_str(args, "turnId", "turn_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let cmd = FailTurnForWatchdogCommand {
                turn_id,
                session_id: opt_str(args, "sessionId", "session_id"),
                run_id: opt_str(args, "runId", "run_id"),
                error: opt_str(args, "error", "error")
                    .unwrap_or_else(|| "watchdog timeout".to_string()),
                reason: opt_str(args, "reason", "reason"),
            };
            Some(blocking_json(state, move || Ok(plane.fail_turn_for_watchdog(cmd))).await)
        }
        "ask_list_pending" => {
            let sid = opt_str(args, "sessionId", "session_id");
            Some(blocking_json(state, move || Ok(plane.list_pending_asks(sid.as_deref()))).await)
        }
        "ask_answer" | "ask_cancel" => Some(handle_ask_mutation(command, args, state, plane).await),
        "ask_expire" => {
            let now_ms = opt_u64(args, "nowMs", "now_ms");
            Some(blocking_json(state, move || Ok(plane.expire_asks(now_ms))).await)
        }
        "control_list_pending_approvals" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(blocking_json(state, move || Ok(plane.list_pending_approvals(&sid))).await)
        }
        "control_approve_request" | "control_cancel_approval_request" => {
            Some(handle_approval_mutation(command, args, state, plane).await)
        }
        "graph_list_ask_waits" => {
            let run_id = match req_str(args, "runId", "run_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(blocking_json(state, move || Ok(plane.graph_list_ask_waits(&run_id))).await)
        }
        _ => None,
    }
}

async fn handle_approval_mutation(
    command: &str,
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
    plane: Arc<HostControlPlane>,
) -> Response<ServerBody> {
    let req_id = match req_str(args, "requestId", "request_id") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let sid = match req_str(args, "sessionId", "session_id") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let Some(version) = opt_u64(args, "expectedVersion", "expected_version")
        .or_else(|| opt_u64(args, "version", "version"))
    else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "missing_version",
            "missing required key `expected_version` or `version`",
        );
    };
    if command == "control_cancel_approval_request" {
        return blocking_json(state, move || {
            let pending = plane.list_pending_approvals(&sid);
            let exists_in_session = pending
                .as_array()
                .is_some_and(|items| {
                    items.iter().any(|item| {
                        item.get("requestId")
                            .and_then(Value::as_str)
                            .is_some_and(|id| id == req_id)
                    })
                });
            if !exists_in_session {
                return Err(format!(
                    "approval_not_found_in_session: approval `{req_id}` is not pending in session `{sid}`"
                ));
            }
            plane.cancel_approval_request(&req_id, version)
        })
        .await;
    }
    blocking_json(state, move || {
        plane.approve_control_request_in_session(&sid, &req_id, version)
    })
    .await
}

async fn handle_ask_mutation(
    command: &str,
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
    plane: Arc<HostControlPlane>,
) -> Response<ServerBody> {
    let req_id = match req_str(args, "requestId", "request_id") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let sid = match req_str(args, "sessionId", "session_id") {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let Some(version) = opt_u64(args, "expectedVersion", "expected_version")
        .or_else(|| opt_u64(args, "version", "version"))
    else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "missing_version",
            "missing required key `expected_version` or `version`",
        );
    };
    if command == "ask_answer" {
        let answer = arg_opt(args, "answer", "answer")
            .cloned()
            .unwrap_or(Value::Null);
        blocking_json(state, move || {
            let mut answered = plane.answer_ask_in_session(&sid, &req_id, version, answer)?;
            if matches!(
                answered.get("landed").and_then(Value::as_str),
                Some("queue")
            ) {
                let run_id = answered
                    .get("request")
                    .and_then(|req| req.get("runId"))
                    .and_then(Value::as_str)
                    .or_else(|| answered.get("runId").and_then(Value::as_str));
                let turn_active = plane.is_session_turn_active(&sid, run_id);
                if let Some(obj) = answered.as_object_mut() {
                    obj.insert("turnActive".to_string(), Value::Bool(turn_active));
                    obj.insert("idleTurnTriggered".to_string(), Value::Bool(false));
                }
            }
            Ok(answered)
        })
        .await
    } else {
        blocking_json(state, move || {
            plane.cancel_ask_in_session(&sid, &req_id, version)
        })
        .await
    }
}

async fn dispatch_workspace_and_settings_rpc(
    command: &str,
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
) -> Option<Response<ServerBody>> {
    let plane = Arc::clone(&state.control_plane);
    match command {
        "get_workspace_root" => {
            Some(blocking_json(state, move || Ok(plane.get_workspace_root())).await)
        }
        "workspace_list" => Some(blocking_json(state, move || Ok(plane.list_workspaces())).await),
        "workspace_create" => {
            let name = match req_str(args, "name", "name") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let root = match req_str(args, "rootPath", "root_path") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(blocking_json(state, move || plane.create_workspace(&name, &root)).await)
        }
        "workspace_rename" => {
            let wid = match req_str(args, "workspaceId", "workspace_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let name = match req_str(args, "name", "name") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(blocking_json(state, move || plane.rename_workspace(&wid, &name)).await)
        }
        "workspace_delete" => {
            let wid = match req_str(args, "workspaceId", "workspace_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(
                blocking_json(state, move || {
                    plane.delete_workspace(&wid).map(|()| Value::Null)
                })
                .await,
            )
        }
        "list_authorizations" => {
            Some(blocking_json(state, move || Ok(plane.list_authorizations())).await)
        }
        "authorize_path" => {
            let path = match req_str(args, "path", "path") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            if is_forbidden_authorize_path(&path) {
                return Some(error_response(
                    StatusCode::FORBIDDEN,
                    "forbidden_path",
                    "authorizing filesystem root or sensitive credential directories is not allowed",
                ));
            }
            let scope = opt_str(args, "scope", "scope").unwrap_or_else(|| "read_write".to_string());
            let canonical_check = tokio::task::spawn_blocking({
                let raw_path = path.clone();
                move || {
                    std::fs::canonicalize(raw_path.trim())
                        .ok()
                        .map(|p| p.to_string_lossy().into_owned())
                }
            })
            .await
            .ok()
            .flatten();
            if let Some(ref canonical) = canonical_check {
                if is_forbidden_authorize_path(canonical) {
                    return Some(error_response(
                        StatusCode::FORBIDDEN,
                        "forbidden_path",
                        "authorizing filesystem root or sensitive credential directories is not allowed",
                    ));
                }
            }
            let target = canonical_check.unwrap_or(path);
            Some(blocking_json(state, move || plane.authorize_path(&target, &scope)).await)
        }
        "revoke_authorization" => {
            let path = match req_str(args, "path", "path") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(blocking_json(state, move || Ok(plane.revoke_authorization(&path))).await)
        }
        "load_app_settings" => {
            Some(blocking_json(state, move || Ok(AppSettingsStore::new().load_view())).await)
        }
        "save_app_settings" => {
            let settings: AppSettings = match req_typed(args, "settings", "settings") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(blocking_json(state, move || AppSettingsStore::new().save_view(settings)).await)
        }
        "load_provider_registry" => {
            Some(blocking_json(state, move || Ok(ProviderRegistryStore::new().load_view())).await)
        }
        "save_provider_registry" => {
            let reg: ProviderRegistryView = match req_typed(args, "registry", "registry") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(blocking_json(state, move || ProviderRegistryStore::new().save_view(reg)).await)
        }
        _ => None,
    }
}

async fn dispatch_team_and_meta_rpc(
    command: &str,
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
) -> Option<Response<ServerBody>> {
    let plane = Arc::clone(&state.control_plane);
    match command {
        "health_check" => Some(blocking_json(state, move || Ok(plane.health_snapshot())).await),
        "inspect_host" => {
            let query = HostInspectionQuery {
                turn_id: opt_str(args, "turnId", "turn_id"),
                session_id: opt_str(args, "sessionId", "session_id"),
                run_id: opt_str(args, "runId", "run_id"),
                include_session: opt_bool(args, "includeSession", "include_session")
                    .unwrap_or(false),
                include_retrieved: opt_bool(args, "includeRetrieved", "include_retrieved")
                    .unwrap_or(false),
                include_sessions: opt_bool(args, "includeSessions", "include_sessions")
                    .unwrap_or(true),
                include_run: opt_bool(args, "includeRun", "include_run").unwrap_or(false),
                include_runs: opt_bool(args, "includeRuns", "include_runs").unwrap_or(false),
            };
            Some(blocking_json(state, move || Ok(plane.inspect(query))).await)
        }
        "list_available_tools" => Some(json_response(
            StatusCode::OK,
            &serde_json::to_value(tools::builtin_turn_tool_contract_views()).unwrap_or(json!([])),
        )),
        "list_capability_sources" => {
            Some(blocking_json(state, move || Ok(plane.list_capability_sources())).await)
        }
        "list_capabilities" => {
            let query = CapabilityListQuery {
                source_id: opt_str(args, "sourceId", "source_id"),
                kind: None,
            };
            Some(blocking_json(state, move || Ok(plane.list_capabilities(query))).await)
        }
        "plan_mode_get" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(blocking_json(state, move || Ok(plane.plan_mode_get(&sid))).await)
        }
        "plan_mode_set" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            let active = opt_bool(args, "active", "active").unwrap_or(false);
            let toggle = if active {
                plan_mode::ModeToggle::Enter
            } else {
                plan_mode::ModeToggle::Exit
            };
            Some(blocking_json(state, move || Ok(plane.plan_mode_set(&sid, toggle))).await)
        }
        "todo_list" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(
                blocking_json(state, move || {
                    todo::todo_list(todo::TodoListArgs {
                        session_id: Some(sid),
                    })
                    .map(|r| r.todos)
                })
                .await,
            )
        }
        "goal_get" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(
                blocking_json(state, move || {
                    goal::get_goal(goal::GetGoalArgs {
                        session_id: Some(sid),
                    })
                    .map(|r| r.goal)
                })
                .await,
            )
        }
        "job_list" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(
                blocking_json(state, move || {
                    jobs::job_list_scoped(jobs::JobListArgs {}, Some(&sid)).map(|r| r.jobs)
                })
                .await,
            )
        }
        "team_get_roster" => {
            let sid = opt_str(args, "sessionId", "session_id").unwrap_or_default();
            Some(
                blocking_json(state, move || {
                    if sid.is_empty() {
                        return Ok(json!([]));
                    }
                    plane.with_team_registry(|| {
                        orchestration::list_agents_for_session(&sid)
                            .and_then(|r| serde_json::to_value(r.agents).map_err(|e| e.to_string()))
                    })
                })
                .await,
            )
        }
        "team_get_tasks" => {
            let sid = opt_str(args, "sessionId", "session_id").unwrap_or_default();
            Some(
                blocking_json(state, move || {
                    if sid.is_empty() {
                        return Ok(json!([]));
                    }
                    plane.with_team_registry(|| {
                        orchestration::team_task_list_for_session(&sid)
                            .and_then(|r| serde_json::to_value(r.tasks).map_err(|e| e.to_string()))
                    })
                })
                .await,
            )
        }
        "team_get_subagent_runs" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(
                blocking_json(state, move || {
                    Ok(plane.with_team_registry(|| {
                        orchestration::list_subagent_runs_for_session(&sid)
                    }))
                })
                .await,
            )
        }
        "team_get_history_agents" => {
            let sid = match req_str(args, "sessionId", "session_id") {
                Ok(v) => v,
                Err(r) => return Some(*r),
            };
            Some(
                blocking_json(state, move || {
                    let view = plane.load_session_runtime_view(SessionRuntimeViewQuery {
                        session_id: Some(sid),
                        turn_id: None,
                        node_id: None,
                        run_id: None,
                    });
                    Ok(history_agents::agents_from_turn_traces(
                        &view.session.turn_trace_history,
                    ))
                })
                .await,
            )
        }
        "team_drain_settlements" => Some(handle_team_drain_settlements(args, state).await),
        _ => None,
    }
}

async fn handle_team_drain_settlements(
    args: &Map<String, Value>,
    state: &Arc<ServerState>,
) -> Response<ServerBody> {
    let plane = Arc::clone(&state.control_plane);
    let sid = opt_str(args, "sessionId", "session_id").unwrap_or_default();
    blocking_json(state, move || {
        if sid.is_empty() {
            return Ok(json!({
                "notices": Vec::<orchestration::SubagentSettlementNotice>::new(),
                "message": "",
                "displayText": "",
                "needsWakeup": false,
            }));
        }
        let notices = plane.with_team_registry(|| {
            orchestration::drain_subagent_settlements_for_session(&sid)
        });
        let (message, display_text, needs_wakeup) = if notices.is_empty() {
            (String::new(), String::new(), false)
        } else {
            (
                orchestration::format_subagent_settlement_message(&notices),
                orchestration::format_settlement_timeline_label(&notices),
                orchestration::settlement_notices_need_lead_wakeup(&notices),
            )
        };
        Ok(json!({
            "notices": notices,
            "message": message,
            "displayText": display_text,
            "needsWakeup": needs_wakeup,
        }))
    })
    .await
}

pub(crate) async fn blocking_json<T, F>(state: &Arc<ServerState>, work: F) -> Response<ServerBody>
where
    T: Serialize + Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    match run_blocking(state, work).await {
        Ok(Ok(val)) => match serde_json::to_value(val) {
            Ok(json_val) => json_response(StatusCode::OK, &json_val),
            Err(err) => error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "serialization_failed",
                format!("failed to serialize rpc result: {err}"),
            ),
        },
        Ok(Err(msg)) => map_core_error(&msg),
        Err(resp) => resp,
    }
}

fn is_forbidden_authorize_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed == "/" || trimmed == "\\" || trimmed.ends_with(":\\") || trimmed.ends_with(":/") {
        return true;
    }
    let path = std::path::Path::new(trimmed);
    if path.parent().is_none() {
        return true;
    }
    crate::web_fs::has_sensitive_segment(path)
}

pub(crate) fn map_core_error(msg: &str) -> Response<ServerBody> {
    let lower = msg.to_ascii_lowercase();
    for code in [
        "ask_scope_required",
        "ask_not_found",
        "ask_version_mismatch",
        "ask_state_conflict",
        "ask_nonce_mismatch",
    ] {
        if lower.contains(code) {
            let status = match code {
                "ask_not_found" => StatusCode::NOT_FOUND,
                "ask_scope_required" => StatusCode::BAD_REQUEST,
                _ => StatusCode::CONFLICT,
            };
            return error_response(status, code, code);
        }
    }
    if lower.contains("mismatch") && lower.contains("session") {
        error_response(
            StatusCode::FORBIDDEN,
            "session_mismatch",
            "session scope mismatch",
        )
    } else if lower.contains("conflict")
        || lower.contains("in_progress")
        || lower.contains("version")
    {
        error_response(
            StatusCode::CONFLICT,
            "conflict",
            "resource conflict or turn already in progress",
        )
    } else {
        eprintln!("[pony-web][rpc] command failed: {msg}");
        error_response(
            StatusCode::BAD_REQUEST,
            "rpc_error",
            "rpc command execution failed",
        )
    }
}

pub(crate) fn arg_opt<'a>(args: &'a Map<String, Value>, camel: &str, snake: &str) -> Option<&'a Value> {
    args.get(camel).or_else(|| args.get(snake))
}

pub(crate) fn req_str(
    args: &Map<String, Value>,
    camel: &str,
    snake: &str,
) -> Result<String, Box<Response<ServerBody>>> {
    arg_opt(args, camel, snake)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .ok_or_else(|| {
            Box::new(error_response(
                StatusCode::BAD_REQUEST,
                "missing_arg",
                format!("missing required string argument '{camel}'"),
            ))
        })
}

pub(crate) fn opt_str(args: &Map<String, Value>, camel: &str, snake: &str) -> Option<String> {
    arg_opt(args, camel, snake)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

pub(crate) fn opt_bool(args: &Map<String, Value>, camel: &str, snake: &str) -> Option<bool> {
    arg_opt(args, camel, snake).and_then(Value::as_bool)
}

pub(crate) fn opt_u64(args: &Map<String, Value>, camel: &str, snake: &str) -> Option<u64> {
    arg_opt(args, camel, snake).and_then(Value::as_u64)
}

pub(crate) fn req_typed<T: DeserializeOwned>(
    args: &Map<String, Value>,
    camel: &str,
    snake: &str,
) -> Result<T, Box<Response<ServerBody>>> {
    let val = arg_opt(args, camel, snake).ok_or_else(|| {
        Box::new(error_response(
            StatusCode::BAD_REQUEST,
            "missing_arg",
            format!("missing required argument '{camel}'"),
        ))
    })?;
    serde_json::from_value(val.clone()).map_err(|err| {
        Box::new(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_args",
            format!("invalid argument '{camel}': {err}"),
        ))
    })
}
