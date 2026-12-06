//! P1-B：事件流注意力分级标签（`decision / milestone / detail`）。
//!
//! 单一真源：所有宿主（Tauri 桌面端、TUI、CLI、HTTP/SSE）均基于本模块的分级枚举与分类函数
//! 降低事件流信息噪音，避免各端各自硬编码事件名集合。

use serde::{Deserialize, Serialize};

use crate::turn_stream_types::TurnStreamEvent;

/// 事件流注意力分级标签（wire: `decision` / `milestone` / `detail`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventAttentionTier {
    /// 需要人介入决策、审批或立即关注终态失败。
    Decision,
    /// 关键生命周期里程碑（回合开始/完成/取消、目标推进或停止等）。
    Milestone,
    /// 高频细粒度增量细节（token delta、推理片段、工具轨迹等）。
    Detail,
}

impl EventAttentionTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Milestone => "milestone",
            Self::Detail => "detail",
        }
    }
}

/// P1-2：审批与决策类事件的结构化决策摘要（供宿主面板/外部消费方无需解析自由文本即可展示风险与建议）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionSummary {
    pub summary: String,
    pub risk_level: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_action: Option<String>,
}

impl DecisionSummary {
    /// 根据待审批请求的 `descriptor_id`、`prompt` 与可选项构造确定性的结构化决策摘要。
    pub fn for_approval(descriptor_id: &str, prompt: &str, options: &[String]) -> Self {
        let lower = descriptor_id.to_ascii_lowercase();
        let risk_level = if lower.contains("run")
            || lower.contains("exec")
            || lower.contains("shell")
            || lower.contains("delete")
            || lower.contains("write")
            || lower.contains("edit")
        {
            "high"
        } else if lower.contains("web") || lower.contains("mcp") || lower.contains("plugin") {
            "medium"
        } else {
            "low"
        };
        let trimmed_prompt = prompt.trim();
        let summary = if trimmed_prompt.is_empty() {
            format!("Approval required for `{descriptor_id}`")
        } else {
            let mut chars = trimmed_prompt.chars();
            let head: String = chars.by_ref().take(120).collect();
            if chars.next().is_some() {
                format!("{head}…")
            } else {
                head
            }
        };
        Self {
            summary,
            risk_level: risk_level.to_string(),
            target: (!descriptor_id.trim().is_empty()).then(|| descriptor_id.trim().to_string()),
            recommended_action: options.first().cloned(),
        }
    }
}

/// 按事件名与载荷相位推导标准注意力分级。
pub fn classify_turn_stream_event(
    event_name: &str,
    payload: &TurnStreamEvent,
) -> EventAttentionTier {
    let name = event_name.trim().to_ascii_lowercase();
    let kind = payload.kind.trim().to_ascii_lowercase();
    let phase = payload
        .phase
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    // 1. Decision：失败、挂起审批、待回答 Ask、阻塞。
    if matches!(
        name.as_str(),
        "turn:failed"
            | "turn:suspended"
            | "turn:ask_pending"
            | "turn:approval_required"
            | "turn:blocked"
    ) || matches!(
        kind.as_str(),
        "failed" | "suspended" | "waiting_approval" | "waiting_user" | "blocked"
    ) || matches!(
        phase.as_str(),
        "failed" | "suspended" | "waiting_approval" | "waiting_user" | "blocked"
    ) {
        return EventAttentionTier::Decision;
    }

    // 2. Milestone：回合生命周期关键边界。
    if matches!(
        name.as_str(),
        "turn:started"
            | "turn:completed"
            | "turn:cancelled"
            | "turn:stop_requested"
            | "goal:changed"
            | "goal:round_started"
            | "goal:rounds_stopped"
    ) || matches!(
        kind.as_str(),
        "started" | "completed" | "cancelled" | "finished"
    ) || matches!(
        phase.as_str(),
        "completed" | "cancelled" | "finished"
    ) {
        return EventAttentionTier::Milestone;
    }

    // 3. Detail：高频流式增量、工具追踪与思考过程。
    EventAttentionTier::Detail
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_event(kind: &str, phase: Option<&str>) -> TurnStreamEvent {
        serde_json::from_value(serde_json::json!({
            "turnId": "t-1",
            "kind": kind,
            "phase": phase
        }))
        .expect("valid TurnStreamEvent")
    }

    #[test]
    fn classifies_decision_milestone_and_detail_tiers() {
        let failed = sample_event("failed", Some("failed"));
        assert_eq!(
            classify_turn_stream_event("turn:failed", &failed),
            EventAttentionTier::Decision
        );

        let suspended = sample_event("suspended", Some("waiting_user"));
        assert_eq!(
            classify_turn_stream_event("turn:suspended", &suspended),
            EventAttentionTier::Decision
        );

        let completed = sample_event("completed", Some("completed"));
        assert_eq!(
            classify_turn_stream_event("turn:completed", &completed),
            EventAttentionTier::Milestone
        );

        let started = sample_event("started", Some("calling_model"));
        assert_eq!(
            classify_turn_stream_event("turn:started", &started),
            EventAttentionTier::Milestone
        );

        let delta = sample_event("delta", Some("streaming"));
        assert_eq!(
            classify_turn_stream_event("turn:delta", &delta),
            EventAttentionTier::Detail
        );
    }
}
