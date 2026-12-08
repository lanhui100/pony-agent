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
