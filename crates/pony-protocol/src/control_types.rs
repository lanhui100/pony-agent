use serde::{Deserialize, Serialize};
use std::str::FromStr;

use crate::execution_policy::PermissionProfile;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PendingControlRequestKind {
    Interaction,
    Approval,
    /// P1-2：泛化挂起——等待外部事件/Webhook/定时回调唤醒。
    ExternalEvent,
    /// P1-2：泛化挂起——等待后台子任务/子代理完成回传。
    SubtaskWait,
}

/// 会话级交互自治轴（与 [`PermissionProfile`] 安全边界正交）。
///
/// - [`AutonomyMode::Interactive`]：允许 `ask_user`（严格持久 HITL，无超时自动放行），
///   越界/敏感操作按审批规则触发人工确认。
/// - [`AutonomyMode::Autonomous`]：用户明确授权自主推进；禁止调用 `ask_user`（会话内由
///   尾部 `<system-reminder>` + `governed_executor` 硬拒绝保 KV-Cache，CLI Headless 静态不挂工具）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutonomyMode {
    #[default]
    Interactive,
    Autonomous,
}

impl AutonomyMode {
    #[must_use]
    pub const fn is_autonomous(self) -> bool {
        matches!(self, Self::Autonomous)
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::Autonomous => "autonomous",
        }
    }
}

impl FromStr for AutonomyMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "interactive" | "standard" | "ask" => Ok(Self::Interactive),
            "autonomous" | "auto" => Ok(Self::Autonomous),
            other => Err(format!(
                "无效的 AutonomyMode 取值 `{other}`（可选：interactive | autonomous）"
            )),
        }
    }
}

/// 交互端（TUI / Desktop）统一三态协作模式，将底层 `PermissionProfile × AutonomyMode × PlanMode`
/// 降维为面向用户的清晰预设：
///
/// - [`CollaborationMode::Standard`]（审批，默认）→ `WorkspaceWrite` + `Interactive`
/// - [`CollaborationMode::Auto`]（自动）→ `FullAccess` + `Autonomous`
/// - [`CollaborationMode::Plan`]（规划）→ `ReadOnly` + `PlanMode` + `Interactive`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollaborationMode {
    #[default]
    Standard,
    Auto,
    Plan,
}

impl CollaborationMode {
    /// 线缆/持久化规范名：`"standard"` / `"auto"` / `"plan"`。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Auto => "auto",
            Self::Plan => "plan",
        }
    }

    /// 中文短标签（2 字对齐，用于状态栏与徽章）：`"审批"` / `"自动"` / `"规划"`。
    #[must_use]
    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::Standard => "审批",
            Self::Auto => "自动",
            Self::Plan => "规划",
        }
    }

    /// 映射到内核权限边界 [`PermissionProfile`]。
    #[must_use]
    pub const fn permission_profile(self) -> PermissionProfile {
        match self {
            Self::Plan => PermissionProfile::ReadOnly,
            Self::Standard => PermissionProfile::WorkspaceWrite,
            Self::Auto => PermissionProfile::FullAccess,
        }
    }

    /// 映射到内核交互自治轴 [`AutonomyMode`]。
    #[must_use]
    pub const fn autonomy_mode(self) -> AutonomyMode {
        match self {
            Self::Auto => AutonomyMode::Autonomous,
            Self::Standard | Self::Plan => AutonomyMode::Interactive,
        }
    }

    /// 是否激活 `PlanMode`。
    #[must_use]
    pub const fn is_plan(self) -> bool {
        matches!(self, Self::Plan)
    }

    /// 映射为宿主 `tool_authorization_mode` 字符串（兼容既有线缆协议）。
    #[must_use]
    pub const fn tool_authorization_mode(self) -> &'static str {
        self.permission_profile().tool_authorization_mode()
    }

    /// 快捷键循环顺序：`Standard`（审批）→ `Auto`（自动）→ `Plan`（规划）→ `Standard`。
    #[must_use]
    pub const fn next_in_cycle(self) -> Self {
        match self {
            Self::Standard => Self::Auto,
            Self::Auto => Self::Plan,
            Self::Plan => Self::Standard,
        }
    }

    /// 从既有 `PermissionProfile`（旧权限档位或历史快照）平滑映射。
    #[must_use]
    pub const fn from_permission_profile(profile: PermissionProfile) -> Self {
        match profile {
            PermissionProfile::ReadOnly => Self::Plan,
            PermissionProfile::WorkspaceWrite => Self::Standard,
            PermissionProfile::FullAccess => Self::Auto,
        }
    }

    /// 宽松解析：同时兼容新名称（`standard`/`auto`/`plan`）与旧 `tool_authorization_mode`
    /// 字符串（`workspace_write`/`full_access`/`read_only` 等）。
    #[must_use]
    pub fn from_mode_or_legacy(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "standard" | "approval" | "ask" | "workspace_write" | "workspace-write" => {
                Some(Self::Standard)
            }
            "auto" | "autonomous" | "full_access" | "full-access" => Some(Self::Auto),
            "plan" | "read_only" | "read-only" | "deny" => Some(Self::Plan),
            _ => None,
        }
    }
}

impl FromStr for CollaborationMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_mode_or_legacy(s).ok_or_else(|| {
            format!("无效的协作模式 `{s}`（可选：standard | auto | plan）")
        })
    }
}

#[cfg(test)]
mod collaboration_mode_tests {
    use super::*;

    #[test]
    fn collaboration_mode_maps_cleanly_to_dual_axes_and_cycles() {
        assert_eq!(CollaborationMode::Standard.label_zh(), "审批");
        assert_eq!(CollaborationMode::Auto.label_zh(), "自动");
        assert_eq!(CollaborationMode::Plan.label_zh(), "规划");

        assert_eq!(CollaborationMode::Standard.permission_profile(), PermissionProfile::WorkspaceWrite);
        assert_eq!(CollaborationMode::Standard.autonomy_mode(), AutonomyMode::Interactive);
        assert!(!CollaborationMode::Standard.is_plan());

        assert_eq!(CollaborationMode::Auto.permission_profile(), PermissionProfile::FullAccess);
        assert_eq!(CollaborationMode::Auto.autonomy_mode(), AutonomyMode::Autonomous);
        assert!(!CollaborationMode::Auto.is_plan());

        assert_eq!(CollaborationMode::Plan.permission_profile(), PermissionProfile::ReadOnly);
        assert_eq!(CollaborationMode::Plan.autonomy_mode(), AutonomyMode::Interactive);
        assert!(CollaborationMode::Plan.is_plan());

        assert_eq!(CollaborationMode::Standard.next_in_cycle(), CollaborationMode::Auto);
        assert_eq!(CollaborationMode::Auto.next_in_cycle(), CollaborationMode::Plan);
        assert_eq!(CollaborationMode::Plan.next_in_cycle(), CollaborationMode::Standard);
    }

    #[test]
    fn collaboration_mode_parses_new_and_legacy_spellings() {
        assert_eq!(CollaborationMode::from_mode_or_legacy("standard"), Some(CollaborationMode::Standard));
        assert_eq!(CollaborationMode::from_mode_or_legacy("workspace_write"), Some(CollaborationMode::Standard));
        assert_eq!(CollaborationMode::from_mode_or_legacy("auto"), Some(CollaborationMode::Auto));
        assert_eq!(CollaborationMode::from_mode_or_legacy("full_access"), Some(CollaborationMode::Auto));
        assert_eq!(CollaborationMode::from_mode_or_legacy("plan"), Some(CollaborationMode::Plan));
        assert_eq!(CollaborationMode::from_mode_or_legacy("read_only"), Some(CollaborationMode::Plan));
        assert_eq!(CollaborationMode::from_mode_or_legacy("unknown"), None);
    }
}
