//! Team 控制面命令（roster / subagent runs / tasks）。

#![expect(clippy::needless_pass_by_value, reason = "Tauri command 参数反序列化要求按值传入")]

use serde_json::Value;

#[tauri::command]
pub(crate) async fn team_get_roster(
    app: tauri::AppHandle,
    session_id: Option<String>,
) -> Result<Value, String> {
    crate::blocking_helper::BlockingHelper::spawn(move || {
        use tauri::Manager;
        let start = std::time::Instant::now();
        let res = app
            .state::<crate::agent::control_plane::HostControlPlane>()
            .with_team_registry(|| team_get_roster_scoped(session_id));
        pony_agent_core::agent::flight_recorder::record_sync_cmd(
            "team_get_roster",
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        res
    })
    .await?
}

fn team_get_roster_scoped(session_id: Option<String>) -> Result<Value, String> {
    let Some(sid) = session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        // Fail-closed：未提供宿主会话 id 时不暴露其他会话的队友名册。
        return Ok(Value::Array(Vec::new()));
    };
    let res = pony_agent_core::agent::orchestration::list_agents_for_session(sid)?;
    let mut enriched = Vec::with_capacity(res.agents.len());
    for member in res.agents {
        let sid = pony_agent_core::agent::orchestration::teammate_session_id(&member.target);
        let mut obj = serde_json::to_value(&member).map_err(|e| e.to_string())?;
        if let Some(map) = obj.as_object_mut() {
            map.insert(
                "session_id".to_string(),
                sid.map_or(Value::Null, Value::String),
            );
        }
        enriched.push(obj);
    }
    Ok(Value::Array(enriched))
}

#[tauri::command]
pub(crate) async fn team_get_subagent_runs(
    app: tauri::AppHandle,
    session_id: String,
) -> Result<Value, String> {
    crate::blocking_helper::BlockingHelper::spawn(move || {
        use tauri::Manager;
        let start = std::time::Instant::now();
        let res = app
            .state::<crate::agent::control_plane::HostControlPlane>()
            .with_team_registry(|| team_get_subagent_runs_scoped(session_id));
        pony_agent_core::agent::flight_recorder::record_sync_cmd(
            "team_get_subagent_runs",
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        res
    })
    .await?
}

fn team_get_subagent_runs_scoped(session_id: String) -> Result<Value, String> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    let runs = pony_agent_core::agent::orchestration::list_subagent_runs_for_session(trimmed);
    serde_json::to_value(runs).map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) async fn team_get_tasks(
    app: tauri::AppHandle,
    session_id: Option<String>,
) -> Result<Value, String> {
    crate::blocking_helper::BlockingHelper::spawn(move || {
        use tauri::Manager;
        let start = std::time::Instant::now();
        let res = app
            .state::<crate::agent::control_plane::HostControlPlane>()
            .with_team_registry(|| team_get_tasks_scoped(session_id));
        pony_agent_core::agent::flight_recorder::record_sync_cmd(
            "team_get_tasks",
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        res
    })
    .await?
}

fn team_get_tasks_scoped(session_id: Option<String>) -> Result<Value, String> {
    let Some(sid) = session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        // Fail-closed：未提供宿主会话 id 时不暴露其他会话的团队任务。
        return Ok(Value::Array(Vec::new()));
    };
    let res = pony_agent_core::agent::orchestration::team_task_list_for_session(sid)?;
    serde_json::to_value(res.tasks).map_err(|e| e.to_string())
}

/// 契约 3：返回历史会话的只读在场智能体行（队友 / 子智能体 / ACP 委派）。
///
/// 口径：经 `HostControlPlane::load_session_runtime_view` 取 `session.turn_trace_history`，交由
/// `pony_agent_core::agent::history_agents::agents_from_turn_traces` 唯一解析器重建；
/// `session_id` 空白 ⇒ 返回空数组（fail-closed，不暴露他人会话）。
///
/// 为什么 async + `BlockingHelper::spawn`：底层 `load_session_runtime_view` 同步读 SQLite 并组装
/// 快照（含 hydrate），在主线程内联执行会在切会话时卡住 UI（ADR-0032；与 `history::load_session_runtime_view`
/// 同口径）。`State` 无法跨线程，故在阻塞闭包内用 `AppHandle::state` 现取。
#[tauri::command]
pub(crate) async fn team_get_history_agents(
    app: tauri::AppHandle,
    session_id: String,
) -> Result<Value, String> {
    let trimmed = session_id.trim().to_string();
    if trimmed.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    crate::blocking_helper::BlockingHelper::spawn(move || {
        use tauri::Manager;
        let view = app
            .state::<crate::agent::control_plane::HostControlPlane>()
            .load_session_runtime_view(
                crate::agent::control_plane::SessionRuntimeViewQuery {
                    turn_id: None,
                    session_id: Some(trimmed),
                    node_id: None,
                    run_id: None,
                },
            );
        let rows = pony_agent_core::agent::history_agents::agents_from_turn_traces(
            &view.session.turn_trace_history,
        );
        serde_json::to_value(rows).map_err(|e| e.to_string())
    })
    .await?
}

#[tauri::command]
pub(crate) async fn team_claim_task(
    app: tauri::AppHandle,
    session_id: Option<String>,
    task_id: String,
    expected_revision: u64,
    owner: String,
) -> Result<Value, String> {
    crate::blocking_helper::BlockingHelper::spawn(move || {
        use tauri::Manager;
        let start = std::time::Instant::now();
        let res = app
            .state::<crate::agent::control_plane::HostControlPlane>()
            .with_team_registry(|| {
                team_claim_task_scoped(session_id, task_id, expected_revision, owner)
            });
        pony_agent_core::agent::flight_recorder::record_sync_cmd(
            "team_claim_task",
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        res
    })
    .await?
}

fn team_claim_task_scoped(
    session_id: Option<String>,
    task_id: String,
    expected_revision: u64,
    owner: String,
) -> Result<Value, String> {
    let args = pony_agent_core::agent::orchestration::TeamTaskUpdateArgs {
        task_id,
        expected_revision,
        action: pony_agent_core::agent::orchestration::TeamTaskAction::Claim,
        owner: Some(owner),
        subject: None,
        description: None,
        write_scopes: None,
        blocked_by: None,
    };
    update_task_for_session(session_id.as_deref(), args)
}

#[tauri::command]
pub(crate) async fn team_complete_task(
    app: tauri::AppHandle,
    session_id: Option<String>,
    task_id: String,
    expected_revision: u64,
) -> Result<Value, String> {
    crate::blocking_helper::BlockingHelper::spawn(move || {
        use tauri::Manager;
        let start = std::time::Instant::now();
        let res = app
            .state::<crate::agent::control_plane::HostControlPlane>()
            .with_team_registry(|| {
                team_complete_task_scoped(session_id, task_id, expected_revision)
            });
        pony_agent_core::agent::flight_recorder::record_sync_cmd(
            "team_complete_task",
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        res
    })
    .await?
}

fn team_complete_task_scoped(
    session_id: Option<String>,
    task_id: String,
    expected_revision: u64,
) -> Result<Value, String> {
    let args = pony_agent_core::agent::orchestration::TeamTaskUpdateArgs {
        task_id,
        expected_revision,
        action: pony_agent_core::agent::orchestration::TeamTaskAction::Complete,
        owner: None,
        subject: None,
        description: None,
        write_scopes: None,
        blocked_by: None,
    };
    update_task_for_session(session_id.as_deref(), args)
}

/// 释放任务（`in_progress → pending`，清空 owner）。
#[tauri::command]
pub(crate) async fn team_release_task(
    app: tauri::AppHandle,
    session_id: Option<String>,
    task_id: String,
    expected_revision: u64,
) -> Result<Value, String> {
    let args = pony_agent_core::agent::orchestration::TeamTaskUpdateArgs {
        task_id,
        expected_revision,
        action: pony_agent_core::agent::orchestration::TeamTaskAction::Release,
        owner: None,
        subject: None,
        description: None,
        write_scopes: None,
        blocked_by: None,
    };
    crate::blocking_helper::BlockingHelper::spawn(move || {
        use tauri::Manager;
        let start = std::time::Instant::now();
        let res = app
            .state::<crate::agent::control_plane::HostControlPlane>()
            .with_team_registry(|| update_task_for_session(session_id.as_deref(), args));
        pony_agent_core::agent::flight_recorder::record_sync_cmd(
            "team_release_task",
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        res
    })
    .await?
}

/// 删除任务（软删除；仍被其它任务依赖时按契约拒绝）。
#[tauri::command]
pub(crate) async fn team_delete_task(
    app: tauri::AppHandle,
    session_id: Option<String>,
    task_id: String,
    expected_revision: u64,
) -> Result<Value, String> {
    let args = pony_agent_core::agent::orchestration::TeamTaskUpdateArgs {
        task_id,
        expected_revision,
        action: pony_agent_core::agent::orchestration::TeamTaskAction::Delete,
        owner: None,
        subject: None,
        description: None,
        write_scopes: None,
        blocked_by: None,
    };
    crate::blocking_helper::BlockingHelper::spawn(move || {
        use tauri::Manager;
        let start = std::time::Instant::now();
        let res = app
            .state::<crate::agent::control_plane::HostControlPlane>()
            .with_team_registry(|| update_task_for_session(session_id.as_deref(), args));
        pony_agent_core::agent::flight_recorder::record_sync_cmd(
            "team_delete_task",
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        res
    })
    .await?
}

/// 编辑任务文本/写域/依赖（至少要给一个字段）。
#[tauri::command]
#[expect(
    clippy::too_many_arguments,
    reason = "Tauri IPC 命令扁平参数签名，与既有前端 invoke 参数契约保持兼容"
)]
pub(crate) async fn team_edit_task(
    app: tauri::AppHandle,
    session_id: Option<String>,
    task_id: String,
    expected_revision: u64,
    subject: Option<String>,
    description: Option<String>,
    write_scopes: Option<Vec<String>>,
    blocked_by: Option<Vec<String>>,
) -> Result<Value, String> {
    let args = pony_agent_core::agent::orchestration::TeamTaskUpdateArgs {
        task_id,
        expected_revision,
        action: pony_agent_core::agent::orchestration::TeamTaskAction::Edit,
        owner: None,
        subject,
        description,
        write_scopes,
        blocked_by,
    };
    crate::blocking_helper::BlockingHelper::spawn(move || {
        use tauri::Manager;
        let start = std::time::Instant::now();
        let res = app
            .state::<crate::agent::control_plane::HostControlPlane>()
            .with_team_registry(|| update_task_for_session(session_id.as_deref(), args));
        pony_agent_core::agent::flight_recorder::record_sync_cmd(
            "team_edit_task",
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        res
    })
    .await?
}

/// 重开已完成任务（`completed → pending`，清空 owner）。
#[tauri::command]
pub(crate) async fn team_reopen_task(
    app: tauri::AppHandle,
    session_id: Option<String>,
    task_id: String,
    expected_revision: u64,
) -> Result<Value, String> {
    let args = pony_agent_core::agent::orchestration::TeamTaskUpdateArgs {
        task_id,
        expected_revision,
        action: pony_agent_core::agent::orchestration::TeamTaskAction::Reopen,
        owner: None,
        subject: None,
        description: None,
        write_scopes: None,
        blocked_by: None,
    };
    crate::blocking_helper::BlockingHelper::spawn(move || {
        use tauri::Manager;
        let start = std::time::Instant::now();
        let res = app
            .state::<crate::agent::control_plane::HostControlPlane>()
            .with_team_registry(|| update_task_for_session(session_id.as_deref(), args));
        pony_agent_core::agent::flight_recorder::record_sync_cmd(
            "team_reopen_task",
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        res
    })
    .await?
}

/// 改派进行中任务（目标必须是已登记成员）。
#[tauri::command]
pub(crate) async fn team_reassign_task(
    app: tauri::AppHandle,
    session_id: Option<String>,
    task_id: String,
    expected_revision: u64,
    owner: String,
) -> Result<Value, String> {
    let args = pony_agent_core::agent::orchestration::TeamTaskUpdateArgs {
        task_id,
        expected_revision,
        action: pony_agent_core::agent::orchestration::TeamTaskAction::Reassign,
        owner: Some(owner),
        subject: None,
        description: None,
        write_scopes: None,
        blocked_by: None,
    };
    crate::blocking_helper::BlockingHelper::spawn(move || {
        use tauri::Manager;
        let start = std::time::Instant::now();
        let res = app
            .state::<crate::agent::control_plane::HostControlPlane>()
            .with_team_registry(|| update_task_for_session(session_id.as_deref(), args));
        pony_agent_core::agent::flight_recorder::record_sync_cmd(
            "team_reassign_task",
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        res
    })
    .await?
}

/// 创建任务（写域为 advisory：重叠只告警、不拦写）。
#[tauri::command]
pub(crate) async fn team_create_task(
    app: tauri::AppHandle,
    session_id: Option<String>,
    subject: String,
    description: String,
    write_scopes: Option<Vec<String>>,
    blocked_by: Option<Vec<String>>,
) -> Result<Value, String> {
    crate::blocking_helper::BlockingHelper::spawn(move || {
        use tauri::Manager;
        let start = std::time::Instant::now();
        let res = app
            .state::<crate::agent::control_plane::HostControlPlane>()
            .with_team_registry(|| {
                team_create_task_scoped(session_id, subject, description, write_scopes, blocked_by)
            });
        pony_agent_core::agent::flight_recorder::record_sync_cmd(
            "team_create_task",
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        res
    })
    .await?
}

fn team_create_task_scoped(
    session_id: Option<String>,
    subject: String,
    description: String,
    write_scopes: Option<Vec<String>>,
    blocked_by: Option<Vec<String>>,
) -> Result<Value, String> {
    let Some(sid) = session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Err("team_create_task requires a host session id".to_string());
    };
    let caller = pony_agent_core::agent::orchestration::TeamCaller::from_session(Some(sid));
    let created = pony_agent_core::agent::orchestration::team_task_create_as(
        pony_agent_core::agent::orchestration::TeamTaskCreateArgs {
            subject,
            description,
            write_scopes,
            blocked_by,
        },
        &caller,
    )?;
    let host = pony_agent_core::agent::orchestration::host_session_for_caller(Some(sid));
    if let Some(ref host_id) = host {
        pony_agent_core::agent::orchestration::set_team_task_host_session(
            &created.task_id,
            host_id,
        );
    }
    let warnings = pony_agent_core::agent::orchestration::task_write_scope_overlap_warnings_for_session(
        &created.write_scopes,
        Some(&created.task_id),
        host.as_deref(),
    );
    serde_json::to_value(serde_json::json!({
        "task": created,
        "write_scope_overlap_warnings": warnings,
    }))
    .map_err(|e| e.to_string())
}

/// 派生队友（`use_worktree` 为写型队友创建独立工作目录，便于并行编译与合入审查）。
#[tauri::command]
#[expect(
    clippy::too_many_arguments,
    reason = "Tauri IPC 命令扁平参数签名，与既有前端 invoke 参数契约保持兼容"
)]
pub(crate) async fn team_spawn_teammate(
    app: tauri::AppHandle,
    session_id: Option<String>,
    name: String,
    description: String,
    prompt: String,
    role: Option<String>,
    context: Option<String>,
    write_scopes: Option<Vec<String>>,
    allowed_tools: Option<Vec<String>>,
    use_worktree: Option<bool>,
) -> Result<Value, String> {
    crate::blocking_helper::BlockingHelper::spawn(move || {
        use tauri::Manager;
        let start = std::time::Instant::now();
        let control_plane = app.state::<crate::agent::control_plane::HostControlPlane>();
        let raw_root = control_plane.get_workspace_root();
        let trimmed_root = raw_root.trim();
        let workspace_root =
            (!trimmed_root.is_empty()).then(|| std::path::Path::new(trimmed_root));
        let args = pony_agent_core::agent::orchestration::SpawnTeammateArgs {
            name,
            role,
            description,
            prompt,
            context,
            timeout: None,
            provider_id: None,
            model_id: None,
            model: None,
            tier: None,
            required_capabilities: None,
            reasoning_effort: None,
            write_scopes,
            allowed_tools,
            use_worktree,
            preset: None,
            external_agent: None,
        };
        let res = control_plane.with_team_registry(|| {
            spawn_teammate_for_session(session_id.as_deref(), workspace_root, args)
        });
        pony_agent_core::agent::flight_recorder::record_sync_cmd(
            "team_spawn_teammate",
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        res
    })
    .await?
}

fn spawn_teammate_for_session(
    session_id: Option<&str>,
    workspace_root: Option<&std::path::Path>,
    args: pony_agent_core::agent::orchestration::SpawnTeammateArgs,
) -> Result<Value, String> {
    let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err("team_spawn_teammate requires a host session id".to_string());
    };
    let caller = pony_agent_core::agent::orchestration::TeamCaller::from_session(Some(sid));
    let host = pony_agent_core::agent::orchestration::host_session_for_caller(Some(sid));
    let res = pony_agent_core::agent::orchestration::spawn_teammate_in_workspace_with_provider_for_host_as(
        args,
        workspace_root,
        None,
        host.as_deref(),
        &caller,
    )?;
    serde_json::to_value(res).map_err(|e| e.to_string())
}

/// 向队友投递一条消息（契约 C7）。
///
/// 归属校验 fail-closed：无宿主会话 id 一律拒绝——跨会话投递会把 A 会话的用户输入
/// 塞进 B 会话的队友收件箱。真正的判据在 core
/// [`pony_agent_core::agent::orchestration::send_message_in_workspace_for_host`]（同一条
/// 真源，模型可见路径也走它），本命令只做参数透传，不造第二套口径。
#[tauri::command]
pub(crate) async fn team_send_message(
    app: tauri::AppHandle,
    session_id: Option<String>,
    target: String,
    message: String,
) -> Result<Value, String> {
    crate::blocking_helper::BlockingHelper::spawn(move || {
        use tauri::Manager;
        let start = std::time::Instant::now();
        let Some(host) = session_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return Err("team_send_message requires a host session id".to_string());
        };
        let control_plane = app.state::<crate::agent::control_plane::HostControlPlane>();
        let raw_root = control_plane.get_workspace_root();
        let trimmed_root = raw_root.trim();
        let workspace_root =
            (!trimmed_root.is_empty()).then(|| std::path::Path::new(trimmed_root));
        let res = control_plane.with_team_registry(|| {
            pony_agent_core::agent::orchestration::send_message_in_workspace_for_host(
                pony_agent_core::agent::orchestration::SendMessageArgs {
                    target,
                    message,
                    mode: None,
                },
                workspace_root,
                Some(host),
            )
        })?;
        pony_agent_core::agent::flight_recorder::record_sync_cmd(
            "team_send_message",
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        serde_json::to_value(res).map_err(|e| e.to_string())
    })
    .await?
}

/// 中断队友（保留收件箱；下一次 drain 边界前停止）。仅 Team Lead 可用。
#[tauri::command]
pub(crate) async fn team_interrupt_agent(
    app: tauri::AppHandle,
    session_id: Option<String>,
    target: String,
    reason: Option<String>,
) -> Result<Value, String> {
    crate::blocking_helper::BlockingHelper::spawn(move || {
        use tauri::Manager;
        let start = std::time::Instant::now();
        let res = app
            .state::<crate::agent::control_plane::HostControlPlane>()
            .with_team_registry(|| team_interrupt_agent_scoped(session_id, target, reason));
        pony_agent_core::agent::flight_recorder::record_sync_cmd(
            "team_interrupt_agent",
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        res
    })
    .await?
}

fn team_interrupt_agent_scoped(
    session_id: Option<String>,
    target: String,
    reason: Option<String>,
) -> Result<Value, String> {
    let Some(sid) = session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Err("team_interrupt_agent requires a host session id".to_string());
    };
    let caller = pony_agent_core::agent::orchestration::TeamCaller::from_session(Some(sid));
    let res = pony_agent_core::agent::orchestration::interrupt_agent_as_for_host(
        pony_agent_core::agent::orchestration::InterruptAgentArgs { target, reason },
        &caller,
        Some(sid),
    )?;
    serde_json::to_value(res).map_err(|e| e.to_string())
}

/// 任务写操作的统一收口：**必须**按宿主会话归属执行。
///
/// 统一走 `team_task_update_as_for_host`，**未提供宿主会话 id 或操作他会话任务时一律拒绝**（fail-closed），
/// 严禁在修改后再覆写任务归属。
fn update_task_for_session(
    session_id: Option<&str>,
    args: pony_agent_core::agent::orchestration::TeamTaskUpdateArgs,
) -> Result<Value, String> {
    let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err("team task update requires a host session id".to_string());
    };
    let caller = pony_agent_core::agent::orchestration::TeamCaller::from_session(Some(sid));
    let host = pony_agent_core::agent::orchestration::host_session_for_caller(Some(sid));
    let res = pony_agent_core::agent::orchestration::team_task_update_as_for_host(
        args,
        &caller,
        host.as_deref(),
    )?;
    let warnings = pony_agent_core::agent::orchestration::task_write_scope_overlap_warnings_for_session(
        &res.write_scopes,
        Some(&res.task_id),
        host.as_deref(),
    );
    serde_json::to_value(serde_json::json!({
        "task": res,
        "write_scope_overlap_warnings": warnings,
    }))
    .map_err(|e| e.to_string())
}

/// 安装桌面端进程级结算就绪推送桥接（`setup_desktop_app` 调用一次，幂等）。
///
/// 当任意后台子智能体/队友/作业写入结算队列后，立即向前端广播 `"session:settlement_ready"`，
/// 让前端无需依赖侧边栏 2s 轮询即可实时唤醒空闲主会话。
pub(crate) fn install_settlement_signal_bridge(app: tauri::AppHandle) {
    use tauri::{Emitter, Manager};
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let control_plane = app.state::<crate::agent::control_plane::HostControlPlane>();
        let app_for_emit = app.clone();
        control_plane.with_team_registry(|| {
            pony_agent_core::agent::orchestration::register_settlement_signal_listener(
                std::sync::Arc::new(move |session_id| {
                    let _ = app_for_emit.emit(
                        "session:settlement_ready",
                        serde_json::json!({ "sessionId": session_id }),
                    );
                    true
                }),
            );
        });
    });
}

/// 取走并清空本会话名下尚未消费的后台子智能体结算通知（与 TUI 同源）。
///
/// 桌面端此前完全没有接入结算回传：后台子智能体跑完后，父会话只能靠轮询
/// `team_get_subagent_runs` 的状态位自行推断，既不主动也不带结果摘要。本命令补上
/// 「拉取即消费」的入口，语义与 TUI 的 `consume_subagent_settlements` 逐字一致：
/// 一次调用取走全部并清空，重复调用不会重复投递同一条。
///
/// Fail-closed：未提供宿主会话 id 时返回空结果对象，绝不跨会话取走他人通知；
/// 返回形状始终为 `{"notices": [...], "message": "...", "displayText": "...", "needsWakeup": bool}`，前端无需做数组/对象异构分支。
#[tauri::command]
pub(crate) async fn team_drain_settlements(
    app: tauri::AppHandle,
    session_id: Option<String>,
) -> Result<Value, String> {
    crate::blocking_helper::BlockingHelper::spawn(move || {
        use tauri::Manager;
        let start = std::time::Instant::now();
        let res = app
            .state::<crate::agent::control_plane::HostControlPlane>()
            .with_team_registry(|| team_drain_settlements_scoped(session_id));
        pony_agent_core::agent::flight_recorder::record_sync_cmd(
            "team_drain_settlements",
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        res
    })
    .await?
}

fn team_drain_settlements_scoped(session_id: Option<String>) -> Result<Value, String> {
    let Some(sid) = session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return serde_json::to_value(serde_json::json!({
            "notices": Vec::<pony_agent_core::agent::orchestration::SubagentSettlementNotice>::new(),
            "message": "",
            "displayText": "",
            "needsWakeup": false,
        }))
        .map_err(|e| e.to_string());
    };
    let notices =
        pony_agent_core::agent::orchestration::drain_subagent_settlements_for_session(sid);
    let (message, display_text, needs_wakeup) = if notices.is_empty() {
        (String::new(), String::new(), false)
    } else {
        (
            pony_agent_core::agent::orchestration::format_subagent_settlement_message(&notices),
            pony_agent_core::agent::orchestration::format_settlement_timeline_label(&notices),
            pony_agent_core::agent::orchestration::settlement_notices_need_lead_wakeup(&notices),
        )
    };
    serde_json::to_value(serde_json::json!({
        "notices": notices,
        "message": message,
        "displayText": display_text,
        "needsWakeup": needs_wakeup,
    }))
    .map_err(|e| e.to_string())
}

/// 当桌面端拉取结算期间发生会话切换、用户抢先发送或进入历史视图时，
/// 将尚未消费的结算通知按原宿主会话安全回放，避免通知与结果摘要丢失。
/// Fail-closed：仅接受 `parent_session_id == session_id` 的条目。
#[tauri::command]
pub(crate) async fn team_requeue_settlements(
    app: tauri::AppHandle,
    session_id: Option<String>,
    notices: Vec<pony_agent_core::agent::orchestration::SubagentSettlementNotice>,
) -> Result<Value, String> {
    crate::blocking_helper::BlockingHelper::spawn(move || {
        use tauri::Manager;
        let start = std::time::Instant::now();
        let res = app
            .state::<crate::agent::control_plane::HostControlPlane>()
            .with_team_registry(|| team_requeue_settlements_scoped(session_id, notices));
        pony_agent_core::agent::flight_recorder::record_sync_cmd(
            "team_requeue_settlements",
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        res
    })
    .await
}

fn team_requeue_settlements_scoped(
    session_id: Option<String>,
    notices: Vec<pony_agent_core::agent::orchestration::SubagentSettlementNotice>,
) -> Value {
    let Some(sid) = session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return serde_json::json!({ "requeued": 0usize });
    };
    let mut requeued = 0usize;
    for notice in notices {
        if notice.parent_session_id.trim() != sid {
            continue;
        }
        pony_agent_core::agent::orchestration::record_subagent_settlement(notice);
        requeued += 1;
    }
    serde_json::json!({ "requeued": requeued })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_id(prefix: &str) -> String {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("{prefix}-{}-{seq}", std::process::id())
    }

    #[test]
    fn update_task_for_session_blocks_cross_session_hijack() {
        let host_a = unique_id("desktop-host-a");
        let host_b = unique_id("desktop-host-b");

        let created = team_create_task_scoped(
            Some(host_b.clone()),
            "host B task".to_string(),
            "owned by B".to_string(),
            None,
            None,
        )
        .expect("host B must create task");
        let task_id = created["task"]["task_id"]
            .as_str()
            .expect("task_id must exist")
            .to_string();

        // 1. 缺失 session_id 必须拒绝
        let missing = team_claim_task_scoped(None, task_id.clone(), 1, "lead".to_string())
            .expect_err("missing session_id must fail-closed");
        assert!(missing.contains("host session id"), "actual: {missing}");

        // 2. 会话 A 不得修改会话 B 的任务，且归属必须仍归属 B
        let cross = team_claim_task_scoped(Some(host_a.clone()), task_id.clone(), 1, "lead".to_string())
            .expect_err("host A must not claim host B task");
        assert!(cross.contains("Task not found"), "actual: {cross}");

        let tasks_a = team_get_tasks_scoped(Some(host_a)).expect("get tasks A");
        assert!(
            !tasks_a
                .as_array()
                .expect("array")
                .iter()
                .any(|t| t["task_id"].as_str() == Some(&task_id)),
            "host A must not hijack task ownership"
        );
        let tasks_b = team_get_tasks_scoped(Some(host_b.clone())).expect("get tasks B");
        let task_b = tasks_b
            .as_array()
            .expect("array")
            .iter()
            .find(|t| t["task_id"].as_str() == Some(&task_id))
            .expect("task must remain owned by host B");
        assert_eq!(task_b["status"].as_str(), Some("pending"));
        assert_eq!(task_b["revision"].as_u64(), Some(1));

        // 3. 会话 B 自己能正常认领与完成（且返回 {"task", "write_scope_overlap_warnings"}）
        let claimed = team_claim_task_scoped(Some(host_b.clone()), task_id.clone(), 1, "lead".to_string())
            .expect("host B must claim own task");
        assert_eq!(claimed["task"]["status"].as_str(), Some("in_progress"));
        assert!(claimed["write_scope_overlap_warnings"].is_array());
        let _ = team_complete_task_scoped(Some(host_b), task_id, 2).expect("host B completes task");
    }

    #[test]
    fn drain_settlements_returns_uniform_object_and_isolates_sessions() {
        let host_a = unique_id("desktop-settle-a");
        let host_b = unique_id("desktop-settle-b");

        // 缺失或空时返回统一对象形状
        let missing = team_drain_settlements_scoped(None).expect("missing session returns ok object");
        assert_eq!(missing["notices"], serde_json::json!([]));
        assert_eq!(missing["message"], serde_json::json!(""));
        assert_eq!(missing["displayText"], serde_json::json!(""));
        assert_eq!(missing["needsWakeup"], serde_json::json!(false));

        let empty = team_drain_settlements_scoped(Some(host_a.clone())).expect("empty returns ok object");
        assert_eq!(empty["notices"], serde_json::json!([]));
        assert_eq!(empty["message"], serde_json::json!(""));
        assert_eq!(empty["displayText"], serde_json::json!(""));
        assert_eq!(empty["needsWakeup"], serde_json::json!(false));

        // 为 host_b 记录结算通知（经公开结算接口验证跨会话隔离与拉取即消费）
        let sub_id = unique_id("subagent");
        pony_agent_core::agent::orchestration::record_subagent_settlement(
            pony_agent_core::agent::orchestration::SubagentSettlementNotice {
                parent_session_id: host_b.clone(),
                subagent_id: sub_id,
                description: "desktop settle check".to_string(),
                stop_reason: "completed".to_string(),
                output_preview: Some("done from bg".to_string()),
                error: None,
                settled_at_ms: 1,
                actor_kind: None,
            },
        );

        let a_drain = team_drain_settlements_scoped(Some(host_a)).expect("drain A");
        assert_eq!(a_drain["notices"], serde_json::json!([]));

        let b_first = team_drain_settlements_scoped(Some(host_b.clone())).expect("drain B first");
        assert_eq!(b_first["notices"].as_array().map(Vec::len), Some(1));
        assert!(
            b_first["message"]
                .as_str()
                .is_some_and(|m| m.contains("desktop settle check")),
            "actual message: {:?}",
            b_first["message"]
        );
        assert!(
            b_first["displayText"]
                .as_str()
                .is_some_and(|t| t.contains("desktop settle check") && t.contains("任务完成")),
            "actual displayText: {:?}",
            b_first["displayText"]
        );
        assert_eq!(b_first["needsWakeup"], serde_json::json!(true));

        // 再次拉取必须已清空
        let b_second = team_drain_settlements_scoped(Some(host_b.clone())).expect("drain B second");
        assert_eq!(b_second["notices"], serde_json::json!([]));
        assert_eq!(b_second["message"], serde_json::json!(""));
        assert_eq!(b_second["displayText"], serde_json::json!(""));
        assert_eq!(b_second["needsWakeup"], serde_json::json!(false));

        // 仅 cancelled 结算时 needsWakeup 必须为 false
        pony_agent_core::agent::orchestration::record_subagent_settlement(
            pony_agent_core::agent::orchestration::SubagentSettlementNotice {
                parent_session_id: host_b.clone(),
                subagent_id: unique_id("subagent-cancel"),
                description: "cancelled bg task".to_string(),
                stop_reason: "cancelled".to_string(),
                output_preview: None,
                error: None,
                settled_at_ms: 2,
                actor_kind: None,
            },
        );
        let b_cancelled = team_drain_settlements_scoped(Some(host_b.clone())).expect("drain B cancelled");
        assert_eq!(b_cancelled["needsWakeup"], serde_json::json!(false));
        assert!(
            b_cancelled["displayText"]
                .as_str()
                .is_some_and(|t| t.contains("已取消")),
            "actual displayText: {:?}",
            b_cancelled["displayText"]
        );

        // requeue 必须 fail-closed 过滤跨会话条目，并允许原会话再次拉取
        let foreign_notice = pony_agent_core::agent::orchestration::SubagentSettlementNotice {
            parent_session_id: "other-session".to_string(),
            subagent_id: unique_id("subagent-foreign"),
            description: "foreign".to_string(),
            stop_reason: "completed".to_string(),
            output_preview: Some("nope".to_string()),
            error: None,
            settled_at_ms: 3,
            actor_kind: None,
        };
        let own_notice = pony_agent_core::agent::orchestration::SubagentSettlementNotice {
            parent_session_id: host_b.clone(),
            subagent_id: unique_id("subagent-requeue"),
            description: "requeued bg task".to_string(),
            stop_reason: "completed".to_string(),
            output_preview: Some("restored".to_string()),
            error: None,
            settled_at_ms: 4,
            actor_kind: None,
        };
        let req_res = team_requeue_settlements_scoped(Some(host_b.clone()), vec![foreign_notice, own_notice]);
        assert_eq!(req_res["requeued"], serde_json::json!(1));
        let b_requeued = team_drain_settlements_scoped(Some(host_b)).expect("drain requeued");
        assert_eq!(b_requeued["notices"].as_array().map(Vec::len), Some(1));
        assert_eq!(b_requeued["needsWakeup"], serde_json::json!(true));
    }

    #[test]
    fn spawn_teammate_for_session_binds_host_and_enforces_ownership() {
        let host_a = unique_id("desktop-spawn-a");
        let host_b = unique_id("desktop-spawn-b");
        let name = unique_id("desktop-worker");

        let make_args = || pony_agent_core::agent::orchestration::SpawnTeammateArgs {
            name: name.clone(),
            role: Some("tester".to_string()),
            description: "desktop spawn".to_string(),
            prompt: String::new(),
            context: Some("fresh".to_string()),
            timeout: None,
            provider_id: None,
            model_id: None,
            model: None,
            tier: None,
            required_capabilities: None,
            reasoning_effort: None,
            write_scopes: None,
            allowed_tools: None,
            use_worktree: None,
            preset: None,
            external_agent: None,
        };

        // 未登记 team-* 伪造会话不得派生
        let forged_err = spawn_teammate_for_session(Some("team-forged-1234"), None, make_args())
            .expect_err("forged team-* session must not spawn");
        assert!(forged_err.contains("verified Team member identity"), "actual: {forged_err}");

        // 宿主 A 派生后：A 名册可见、B 名册不可见、B 不能中断、A 可中断
        let spawned = spawn_teammate_for_session(Some(&host_a), None, make_args())
            .expect("host A spawn must succeed");
        let target = spawned["member"]["target"]
            .as_str()
            .expect("target")
            .to_string();

        let roster_a = team_get_roster_scoped(Some(host_a.clone())).expect("roster A");
        assert!(roster_a
            .as_array()
            .expect("array")
            .iter()
            .any(|m| m["target"].as_str() == Some(&target)));

        let roster_b = team_get_roster_scoped(Some(host_b.clone())).expect("roster B");
        assert!(!roster_b
            .as_array()
            .expect("array")
            .iter()
            .any(|m| m["target"].as_str() == Some(&target)));

        let cross_int = team_interrupt_agent_scoped(Some(host_b), target.clone(), None)
            .expect_err("host B must not interrupt host A teammate");
        assert!(cross_int.contains("another host session"), "actual: {cross_int}");

        let own_int = team_interrupt_agent_scoped(Some(host_a), target, None)
            .expect("host A must interrupt own teammate");
        assert_eq!(own_int["success"], serde_json::json!(true));
    }
}
