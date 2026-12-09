//! Team 控制面命令（roster / subagent runs / tasks）。

#![expect(clippy::needless_pass_by_value, reason = "Tauri command 参数反序列化要求按值传入")]

use serde_json::Value;

#[tauri::command]
pub(crate) fn team_get_roster(session_id: Option<String>) -> Result<Value, String> {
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
pub(crate) fn team_get_subagent_runs(session_id: String) -> Result<Value, String> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    let runs = pony_agent_core::agent::orchestration::list_subagent_runs_for_session(trimmed);
    serde_json::to_value(runs).map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn team_get_tasks(session_id: Option<String>) -> Result<Value, String> {
    let Some(sid) = session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        // Fail-closed：未提供宿主会话 id 时不暴露其他会话的团队任务。
        return Ok(Value::Array(Vec::new()));
    };
    let res = pony_agent_core::agent::orchestration::team_task_list_for_session(sid)?;
    serde_json::to_value(res.tasks).map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn team_claim_task(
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
pub(crate) fn team_complete_task(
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
pub(crate) fn team_release_task(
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
    update_task_for_session(session_id.as_deref(), args)
}

/// 删除任务（软删除；仍被其它任务依赖时按契约拒绝）。
#[tauri::command]
pub(crate) fn team_delete_task(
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
    update_task_for_session(session_id.as_deref(), args)
}

/// 编辑任务文本/写域/依赖（至少要给一个字段）。
#[tauri::command]
pub(crate) fn team_edit_task(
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
    update_task_for_session(session_id.as_deref(), args)
}

/// 重开已完成任务（`completed → pending`，清空 owner）。
#[tauri::command]
pub(crate) fn team_reopen_task(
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
    update_task_for_session(session_id.as_deref(), args)
}

/// 改派进行中任务（目标必须是已登记成员）。
#[tauri::command]
pub(crate) fn team_reassign_task(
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
    update_task_for_session(session_id.as_deref(), args)
}

/// 创建任务（写域为 advisory：重叠只告警、不拦写）。
#[tauri::command]
pub(crate) fn team_create_task(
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
    if let Some(host) = pony_agent_core::agent::orchestration::host_session_for_caller(Some(sid)) {
        pony_agent_core::agent::orchestration::set_team_task_host_session(
            &created.task_id,
            &host,
        );
    }
    let warnings = pony_agent_core::agent::orchestration::task_write_scope_overlap_warnings(
        &created.write_scopes,
        Some(&created.task_id),
    );
    serde_json::to_value(serde_json::json!({
        "task": created,
        "write_scope_overlap_warnings": warnings,
    }))
    .map_err(|e| e.to_string())
}

/// 派生队友。
///
/// 注意：队友侧**暂不支持** `use_worktree` —— 运行时 `SubagentRunRequest.use_worktree` 在队友驱动
/// 路径（`orchestration.rs` 的队友 turn 请求）仍硬编码 `false`，且 `SpawnTeammateArgs` 无该字段。
/// 待 P2-5 把该能力接到队友侧后，再在此命令补参数（此处**不**伪造一个不生效的入参）。
#[tauri::command]
pub(crate) fn team_spawn_teammate(
    session_id: Option<String>,
    name: String,
    description: String,
    prompt: String,
    role: Option<String>,
    context: Option<String>,
    write_scopes: Option<Vec<String>>,
    allowed_tools: Option<Vec<String>>,
) -> Result<Value, String> {
    let Some(sid) = session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Err("team_spawn_teammate requires a host session id".to_string());
    };
    let args = pony_agent_core::agent::orchestration::SpawnTeammateArgs {
        name,
        role,
        description,
        prompt,
        context,
        provider_id: None,
        model_id: None,
        write_scopes,
        allowed_tools,
    };
    let res = pony_agent_core::agent::orchestration::spawn_teammate_in_workspace(args, None)?;
    let _ = sid;
    serde_json::to_value(res).map_err(|e| e.to_string())
}

/// 中断队友（保留收件箱；下一次 drain 边界前停止）。仅 Team Lead 可用。
#[tauri::command]
pub(crate) fn team_interrupt_agent(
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
/// 此前桌面端的 claim/complete 直接调 `team_task_update`（内部固定以 Lead 身份），完全绕过
/// P0 落地的跨会话归属门——桌面端能改到别的会话的任务板。现统一走 `team_task_update_as`
/// + `set_team_task_host_session`，且**未提供宿主会话 id 时拒绝**（fail-closed）。
fn update_task_for_session(
    session_id: Option<&str>,
    args: pony_agent_core::agent::orchestration::TeamTaskUpdateArgs,
) -> Result<Value, String> {
    let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err("team task update requires a host session id".to_string());
    };
    let caller = pony_agent_core::agent::orchestration::TeamCaller::from_session(Some(sid));
    let task_id = args.task_id.clone();
    let res = pony_agent_core::agent::orchestration::team_task_update_as(args, &caller)?;
    if let Some(host) = pony_agent_core::agent::orchestration::host_session_for_caller(Some(sid)) {
        pony_agent_core::agent::orchestration::set_team_task_host_session(&task_id, &host);
    }
    let warnings = pony_agent_core::agent::orchestration::task_write_scope_overlap_warnings(
        &res.write_scopes,
        Some(&res.task_id),
    );
    serde_json::to_value(serde_json::json!({
        "task": res,
        "write_scope_overlap_warnings": warnings,
    }))
    .map_err(|e| e.to_string())
}

/// 取走并清空本会话名下尚未消费的后台子智能体结算通知（与 TUI 同源）。
///
/// 桌面端此前完全没有接入结算回传：后台子智能体跑完后，父会话只能靠轮询
/// `team_get_subagent_runs` 的状态位自行推断，既不主动也不带结果摘要。本命令补上
/// 「拉取即消费」的入口，语义与 TUI 的 `consume_subagent_settlements` 逐字一致：
/// 一次调用取走全部并清空，重复调用不会重复投递同一条。
///
/// Fail-closed：未提供宿主会话 id 时返回空数组，绝不跨会话取走他人通知。
#[tauri::command]
pub(crate) fn team_drain_settlements(session_id: Option<String>) -> Result<Value, String> {
    let Some(sid) = session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Value::Array(Vec::new()));
    };
    let notices =
        pony_agent_core::agent::orchestration::drain_subagent_settlements_for_session(sid);
    if notices.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    // 同时回传可直接展示的整段文本与逐条结构：前者供 UI 直接呈现，后者供按条处理。
    let message =
        pony_agent_core::agent::orchestration::format_subagent_settlement_message(&notices);
    serde_json::to_value(serde_json::json!({
        "notices": notices,
        "message": message,
    }))
    .map_err(|e| e.to_string())
}
