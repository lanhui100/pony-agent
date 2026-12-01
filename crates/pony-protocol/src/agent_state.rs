//! 单 Agent 唯一权威 7 态运行状态模型（P0-3）。
//!
//! 解决状态分散在 `CanonicalTurnPhase`、`GraphRunPhase`、`TurnStatus`、`AskLifecycleState`、
//! `SubagentRunStatus` 五套枚举且缺少心跳租约导致的“前端猜状态”与“重启僵尸态”问题。

use serde::{Deserialize, Serialize};

use crate::hooks::{CanonicalGraphRunPhase, CanonicalTurnPhase};

/// 单 Agent 权威 7 态运行状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRuntimeStateKind {
    /// 空闲，可接收新指令。
    Idle,
    /// 正在执行中（含思考、流式输出、调用工具等）。
    Working,
    /// 已挂起，等待人工审批或问答决策。
    WaitingApproval,
    /// 已挂起，等待外部异步回调、子任务或定时唤醒。
    WaitingExternal,
    /// 因模型限流、配额或策略处于退避冷却中。
    Cooldown,
    /// 异常中断（例如进程崩溃/租约过期/被强制停止），可恢复或重试。
    Interrupted,
    /// 执行失败，需人工查看原因或重试。
    Failed,
}

/// 在当前状态下，控制面/外部调用方允许对 Agent 执行的操作。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentAllowedAction {
    Cancel,
    Resume,
    Retry,
    Approve,
    Reject,
}

impl AgentRuntimeStateKind {
    /// 将单回合阶段投影到权威 7 态。
    pub fn from_canonical_turn_phase(phase: CanonicalTurnPhase) -> Self {
        match phase {
            CanonicalTurnPhase::Created
            | CanonicalTurnPhase::Preparing
            | CanonicalTurnPhase::BuildingContext
            | CanonicalTurnPhase::CallingModel
            | CanonicalTurnPhase::StreamingResponse
            | CanonicalTurnPhase::ExecutingTool
            | CanonicalTurnPhase::ToolResultIntegrating
            | CanonicalTurnPhase::Checkpointing => Self::Working,
            CanonicalTurnPhase::Completed => Self::Idle,
            CanonicalTurnPhase::Failed => Self::Failed,
            CanonicalTurnPhase::Cancelled => Self::Interrupted,
        }
    }

    /// 将跨回合运行阶段投影到权威 7 态。
    ///
    /// 注意：若调用方仅从持久化存储读取到 `Running` 但内存无活跃心跳租约，
    /// 应由控制面改判为 `Interrupted`（而非伪装活跃）。
    pub fn from_graph_run_phase(phase: CanonicalGraphRunPhase) -> Self {
        match phase {
            CanonicalGraphRunPhase::Ready | CanonicalGraphRunPhase::Completed => Self::Idle,
            CanonicalGraphRunPhase::Running => Self::Working,
            CanonicalGraphRunPhase::WaitingUser => Self::WaitingApproval,
            CanonicalGraphRunPhase::Paused | CanonicalGraphRunPhase::Cancelled => Self::Interrupted,
            CanonicalGraphRunPhase::Failed => Self::Failed,
        }
    }

    /// 返回当前状态默认允许的控制动作集合。
    pub fn default_allowed_actions(self) -> Vec<AgentAllowedAction> {
        match self {
            Self::Idle => Vec::new(),
            Self::Working => vec![AgentAllowedAction::Cancel],
            Self::WaitingApproval => vec![
                AgentAllowedAction::Approve,
                AgentAllowedAction::Reject,
                AgentAllowedAction::Cancel,
            ],
            Self::WaitingExternal => vec![AgentAllowedAction::Cancel],
            Self::Cooldown => vec![AgentAllowedAction::Cancel],
            Self::Interrupted => vec![AgentAllowedAction::Resume, AgentAllowedAction::Retry],
            Self::Failed => vec![AgentAllowedAction::Retry],
        }
    }

    /// 是否需要人类主动关注（等审批 / 异常中断 / 失败）。
    pub fn needs_human_attention(self) -> bool {
        matches!(
            self,
            Self::WaitingApproval | Self::Interrupted | Self::Failed
        )
    }
}

/// 单 Agent 实时权威运行状态快照（可供内部自检、UI 观察窗口与外部 HTTP/SSE 统一读取）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRuntimeStateSnapshot {
    pub session_id: String,
    pub state: AgentRuntimeStateKind,
    /// 可选细粒度子阶段描述（如 `calling_model`、`executing_tool:publish`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase_detail: Option<String>,
    /// 本轮运行开始时间（Unix ms）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    /// 状态最近更新或心跳时间（Unix ms）。
    pub updated_at_ms: u64,
    /// 活跃 `Working` 态的心跳租约截止时间（Unix ms）；过期即自动判为 `Interrupted`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_expires_at_ms: Option<u64>,
    /// 面向人或外部系统的简明阻塞/失败说明。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocking_reason: Option<String>,
    /// 若处于 `WaitingApproval`，关联的待审批请求 ID。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_ask_id: Option<String>,
    /// 当前允许执行的控制动作。
    #[serde(default)]
    pub allowed_actions: Vec<AgentAllowedAction>,
}

impl AgentRuntimeStateSnapshot {
    /// 构造空闲态快照。
    pub fn idle(session_id: impl Into<String>, now_ms: u64) -> Self {
        Self {
            session_id: session_id.into(),
            state: AgentRuntimeStateKind::Idle,
            phase_detail: None,
            started_at_ms: None,
            updated_at_ms: now_ms,
            lease_expires_at_ms: None,
            blocking_reason: None,
            pending_ask_id: None,
            allowed_actions: AgentRuntimeStateKind::Idle.default_allowed_actions(),
        }
    }

    /// 在指定时刻 `now_ms` 计算有效状态：若 `Working` 态的心跳租约已过期，
    /// 自动投影为 `Interrupted`（彻底杜绝进程失联后的僵尸 `Working` 假状态）。
    pub fn effective_at(&self, now_ms: u64) -> Self {
        if self.state == AgentRuntimeStateKind::Working {
            if let Some(expires_at) = self.lease_expires_at_ms {
                if now_ms >= expires_at {
                    return Self {
                        session_id: self.session_id.clone(),
                        state: AgentRuntimeStateKind::Interrupted,
                        phase_detail: self.phase_detail.clone(),
                        started_at_ms: self.started_at_ms,
                        updated_at_ms: self.updated_at_ms,
                        lease_expires_at_ms: Some(expires_at),
                        blocking_reason: Some(
                            self.blocking_reason
                                .clone()
                                .unwrap_or_else(|| "heartbeat_lease_expired".to_string()),
                        ),
                        pending_ask_id: None,
                        allowed_actions: AgentRuntimeStateKind::Interrupted
                            .default_allowed_actions(),
                    };
                }
            }
        }
        self.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_working_lease_projects_to_interrupted() {
        let snap = AgentRuntimeStateSnapshot {
            session_id: "sess-1".to_string(),
            state: AgentRuntimeStateKind::Working,
            phase_detail: Some("calling_model".to_string()),
            started_at_ms: Some(1_000),
            updated_at_ms: 1_000,
            lease_expires_at_ms: Some(31_000),
            blocking_reason: None,
            pending_ask_id: None,
            allowed_actions: AgentRuntimeStateKind::Working.default_allowed_actions(),
        };

        assert_eq!(snap.effective_at(20_000).state, AgentRuntimeStateKind::Working);
        let expired = snap.effective_at(31_000);
        assert_eq!(expired.state, AgentRuntimeStateKind::Interrupted);
        assert_eq!(
            expired.blocking_reason.as_deref(),
            Some("heartbeat_lease_expired")
        );
        assert!(expired.allowed_actions.contains(&AgentAllowedAction::Resume));
        assert!(expired.state.needs_human_attention());
    }

    #[test]
    fn phase_projections_cover_canonical_states() {
        assert_eq!(
            AgentRuntimeStateKind::from_canonical_turn_phase(CanonicalTurnPhase::CallingModel),
            AgentRuntimeStateKind::Working
        );
        assert_eq!(
            AgentRuntimeStateKind::from_canonical_turn_phase(CanonicalTurnPhase::Cancelled),
            AgentRuntimeStateKind::Interrupted
        );
        assert_eq!(
            AgentRuntimeStateKind::from_graph_run_phase(CanonicalGraphRunPhase::WaitingUser),
            AgentRuntimeStateKind::WaitingApproval
        );
    }
}
