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
    task_id: String,
    expected_revision: u64,
    owner: String,
) -> Result<Value, String> {
    let args = pony_agent_core::agent::tools::TeamTaskUpdateArgs {
        task_id,
        expected_revision,
        action: pony_agent_core::agent::tools::TeamTaskAction::Claim,
        owner: Some(owner),
        subject: None,
        description: None,
        write_scopes: None,
        blocked_by: None,
    };
    let res = pony_agent_core::agent::tools::team_task_update(args)?;
    serde_json::to_value(res).map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn team_complete_task(task_id: String, expected_revision: u64) -> Result<Value, String> {
    let args = pony_agent_core::agent::tools::TeamTaskUpdateArgs {
        task_id,
        expected_revision,
        action: pony_agent_core::agent::tools::TeamTaskAction::Complete,
        owner: None,
        subject: None,
        description: None,
        write_scopes: None,
        blocked_by: None,
    };
    let res = pony_agent_core::agent::tools::team_task_update(args)?;
    serde_json::to_value(res).map_err(|e| e.to_string())
}
