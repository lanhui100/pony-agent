//! 子智能体与队友的实时活动快照更新与流事件摘要提取。

use super::{bump_team_activity, teammate_session_id, truncate_preview};

/// 为已登记的子代理运行补充实际解析出的模型名（未知 id 或空白静默忽略）。
pub fn set_subagent_run_model(session_id: &str, model: Option<&str>) {
    let target = session_id.trim();
    let Some(model) = model.map(str::trim).filter(|m| !m.is_empty()) else {
        return;
    };
    if target.is_empty() {
        return;
    }
    let mut changed = false;
    {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let mut lock = team_reg.subagent_runs();
        if let Some(record) = lock
            .as_mut()
            .and_then(|runs| runs.iter_mut().rev().find(|run| run.session_id == target))
        {
            if record.model.as_deref() != Some(model) {
                record.model = Some(model.to_string());
                changed = true;
            }
        }
    }
    if changed {
        bump_team_activity();
    }
}

/// 为已登记的 `SubagentRunRecord` 写入 `name` 与 `role`（去除首尾空白、过滤空串）。
pub fn set_subagent_run_identity(session_id: &str, name: Option<&str>, role: Option<&str>) {
    let target = session_id.trim();
    if target.is_empty() {
        return;
    }
    let normalized_name = name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let normalized_role = role
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if normalized_name.is_none() && normalized_role.is_none() {
        return;
    }
    let mut changed = false;
    {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let mut lock = team_reg.subagent_runs();
        if let Some(record) = lock
            .as_mut()
            .and_then(|runs| runs.iter_mut().rev().find(|run| run.session_id == target))
        {
            if normalized_name.is_some() && record.name != normalized_name {
                record.name = normalized_name;
                changed = true;
            }
            if normalized_role.is_some() && record.role != normalized_role {
                record.role = normalized_role;
                changed = true;
            }
        }
    }
    if changed {
        bump_team_activity();
    }
}

fn normalize_single_line_activity(text: &str, max_chars: usize) -> Option<String> {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_preview(&collapsed, max_chars)
}

/// 按 `session_id` 同步更新 `SubagentRunRecord` 与 `TeammateMember` 的实时活动快照字段。
///
/// 语义：`Some(Some(s))` 写入截断后的非空单行摘要，`Some(None)` 清空，`None` 保持原值。
pub fn update_agent_live_activity(
    session_id: &str,
    last_completed_message: Option<Option<&str>>,
    runtime_status_text: Option<Option<&str>>,
    output_preview: Option<Option<&str>>,
) {
    let target = session_id.trim();
    if target.is_empty() {
        return;
    }
    let next_last_completed = last_completed_message
        .map(|opt| opt.and_then(|s| normalize_single_line_activity(s, 120)));
    let next_status_text = runtime_status_text
        .map(|opt| opt.and_then(|s| normalize_single_line_activity(s, 120)));
    let next_output_preview = output_preview
        .map(|opt| opt.and_then(|s| normalize_single_line_activity(s, 160)));
    let mut changed = false;
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    {
        let mut lock = team_reg.subagent_runs();
        if let Some(record) = lock
            .as_mut()
            .and_then(|runs| runs.iter_mut().rev().find(|run| run.session_id == target))
        {
            if let Some(ref value) = next_last_completed {
                if record.last_completed_message != *value {
                    record.last_completed_message.clone_from(value);
                    changed = true;
                }
            }
            if let Some(ref value) = next_status_text {
                if record.runtime_status_text != *value {
                    record.runtime_status_text.clone_from(value);
                    changed = true;
                }
            }
            if let Some(ref value) = next_output_preview {
                if record.output_preview != *value {
                    record.output_preview.clone_from(value);
                    changed = true;
                }
            }
        }
    }
    // 先读取成员 target 列表再锁外经 teammate_session_id 匹配，避免跨锁嵌套
    let candidate_targets: Vec<String> = {
        let lock = team_reg.teammates();
        lock.as_ref()
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default()
    };
    let matched_targets: Vec<String> = candidate_targets
        .into_iter()
        .filter(|member_target| teammate_session_id(member_target).as_deref() == Some(target))
        .collect();
    if !matched_targets.is_empty() {
        let mut lock = team_reg.teammates();
        if let Some(map) = lock.as_mut() {
            for member_target in matched_targets {
                if let Some(member) = map.get_mut(&member_target) {
                    if let Some(ref value) = next_last_completed {
                        if member.last_completed_message != *value {
                            member.last_completed_message.clone_from(value);
                            changed = true;
                        }
                    }
                    if let Some(ref value) = next_status_text {
                        if member.runtime_status_text != *value {
                            member.runtime_status_text.clone_from(value);
                            changed = true;
                        }
                    }
                    if let Some(ref value) = next_output_preview {
                        if member.output_preview != *value {
                            member.output_preview.clone_from(value);
                            changed = true;
                        }
                    }
                }
            }
        }
    }
    if changed {
        bump_team_activity();
    }
}

/// 实时运行态文案的三态更新指令。
pub(crate) enum LiveStatusUpdate {
    Unchanged,
    Clear,
    Set(String),
}

impl LiveStatusUpdate {
    pub(crate) fn as_option_ref(&self) -> Option<Option<&str>> {
        match self {
            Self::Unchanged => None,
            Self::Clear => Some(None),
            Self::Set(text) => Some(Some(text.as_str())),
        }
    }
}

/// 从子会话流事件中提取实时进度摘要（严禁把 `reasoning_content` 写入消息摘要）。
pub(crate) fn extract_live_event_activity(
    name: &str,
    payload: &crate::agent::runtime::TurnStreamEvent,
) -> (Option<String>, Option<String>, LiveStatusUpdate) {
    let is_suspended = payload.phase.as_deref()
        == Some(crate::agent::runtime::SUSPENDED_TURN_PHASE)
        || name == "turn:suspended";
    let session_id = payload
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let last_completed = payload.tool_activities.as_ref().and_then(|activities| {
        activities
            .iter()
            .rev()
            .find(|act| {
                matches!(
                    act.status.as_str(),
                    "completed" | "failed" | "done" | "error" | "ok"
                )
            })
            .map(|act| {
                let tool_name = act.name.trim();
                let desc = act.description.trim();
                if desc.is_empty() {
                    tool_name.to_string()
                } else {
                    format!("{tool_name}: {desc}")
                }
            })
    });
    let status_text = if is_suspended {
        LiveStatusUpdate::Set("等待确认授权...".to_string())
    } else {
        match name {
            "turn:completed" | "turn:failed" | "turn:cancelled" => LiveStatusUpdate::Clear,
            _ => {
                let running_tool = payload.tool_activities.as_ref().and_then(|activities| {
                    activities
                        .iter()
                        .rev()
                        .find(|act| act.status == "running")
                        .map(|act| format!("执行工具: {}...", act.name.trim()))
                });
                let planned_tool = payload.tool_activities.as_ref().and_then(|activities| {
                    activities
                        .iter()
                        .rev()
                        .find(|act| act.status == "planned")
                        .map(|act| format!("准备调用工具: {}...", act.name.trim()))
                });
                if let Some(status) = running_tool.or(planned_tool) {
                    LiveStatusUpdate::Set(status)
                } else if name == "turn:delta"
                    && payload.text.as_deref().is_some_and(|t| !t.trim().is_empty())
                {
                    LiveStatusUpdate::Set("正在回复...".to_string())
                } else if name == "turn:delta"
                    && payload
                        .reasoning_content
                        .as_deref()
                        .is_some_and(|t| !t.trim().is_empty())
                {
                    LiveStatusUpdate::Set("思考中...".to_string())
                } else if name == "turn:started" {
                    LiveStatusUpdate::Set("正在处理...".to_string())
                } else {
                    LiveStatusUpdate::Unchanged
                }
            }
        }
    };
    (session_id, last_completed, status_text)
}
