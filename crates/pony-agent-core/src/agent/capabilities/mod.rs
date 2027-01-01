//! Wave 2：位于 `pony-agent-core` 层的 3 个编排/ACP 垂直能力模块（覆盖 12 项内建 primitive）。
//!
//! 归属 `pony-agent-core` 而非 `pony-tools`，严守单向 crate 分层（零反向依赖 `pony-acp` / `pony-agent-core`）。

use pony_protocol::tool_contract::tool_ids::{
    TOOL_ACP_DELEGATE, TOOL_DRAIN_INBOX, TOOL_INTERRUPT_AGENT, TOOL_LIST_AGENTS,
    TOOL_SEND_MESSAGE, TOOL_SPAWN_TEAMMATE, TOOL_SUBAGENT, TOOL_TEAM_TASK_CREATE,
    TOOL_TEAM_TASK_GET, TOOL_TEAM_TASK_LIST, TOOL_TEAM_TASK_UPDATE, TOOL_UPDATE_TEAMMATE_SCOPE,
    TOOL_WORKFLOW,
};
use pony_tools::capabilities::{AssemblyContext, CapabilityCategory, CapabilityModule, ToolBinding};

/// 只读子智能体编排能力（1 项内建 primitive：`subagent`）。
///
/// 专供 `headless_readonly` / PR Review 并行复核使用；与 `FullTeamOrchestrationModule` 互斥
/// （同时挂载将在 `AgentAssembler` 装配期触发重复 primitive 硬错）。
#[derive(Debug)]
pub struct ReadOnlySubagentModule;

impl CapabilityModule for ReadOnlySubagentModule {
    fn id(&self) -> &'static str {
        "readonly_subagent"
    }

    fn category(&self) -> CapabilityCategory {
        CapabilityCategory::Orchestration
    }

    fn register(&self, ctx: &mut AssemblyContext<'_>) {
        ctx.assembler.register(ToolBinding::BuiltIn {
            primitive: TOOL_SUBAGENT,
        });
    }
}

/// 完整团队编排能力（12 项内建 primitive，不含 `acp_delegate`）。
///
/// 与 `ReadOnlySubagentModule` 互斥；所有子智能体/队友/workflow 派生链强制执行 `parent_policy.narrow(&child_policy)`。
#[derive(Debug)]
pub struct FullTeamOrchestrationModule;

impl CapabilityModule for FullTeamOrchestrationModule {
    fn id(&self) -> &'static str {
        "full_team_orchestration"
    }

    fn category(&self) -> CapabilityCategory {
        CapabilityCategory::Orchestration
    }

    fn register(&self, ctx: &mut AssemblyContext<'_>) {
        for primitive in [
            TOOL_SUBAGENT,
            TOOL_WORKFLOW,
            TOOL_SPAWN_TEAMMATE,
            TOOL_LIST_AGENTS,
            TOOL_SEND_MESSAGE,
            TOOL_INTERRUPT_AGENT,
            TOOL_UPDATE_TEAMMATE_SCOPE,
            TOOL_DRAIN_INBOX,
            TOOL_TEAM_TASK_CREATE,
            TOOL_TEAM_TASK_UPDATE,
            TOOL_TEAM_TASK_LIST,
            TOOL_TEAM_TASK_GET,
        ] {
            ctx.assembler.register(ToolBinding::BuiltIn { primitive });
        }
    }
}

/// ACP 外部代理委派能力（1 项内建 primitive：`acp_delegate`）。
///
/// 独立拆出以对齐模块级纯挂载粒度；仅 `interactive_full` 默认挂载；
/// `NonInteractive` 下强制注入 `FailClosedPermissionHandler`，且 `capabilities_hint.{fs,terminal}`
/// 强制与父 `ExecutionPolicy` 求交。
#[derive(Debug)]
pub struct AcpDelegateModule;

impl CapabilityModule for AcpDelegateModule {
    fn id(&self) -> &'static str {
        "acp_delegate"
    }

    fn category(&self) -> CapabilityCategory {
        CapabilityCategory::Orchestration
    }

    fn register(&self, ctx: &mut AssemblyContext<'_>) {
        ctx.assembler.register(ToolBinding::BuiltIn {
            primitive: TOOL_ACP_DELEGATE,
        });
    }
}


/// 队友协作能力（6 项非派生团队协作 primitive：收发消息、查成员、认领/更新共享任务）。
///
/// 专供 `spawn_teammate` 派生的队友回合使用：不暴露 `subagent` / `workflow` / `spawn_teammate` /
/// `interrupt_agent` / `update_teammate_scope` / `acp_delegate` / `team_task_create`，防止嵌套派生与越权控制。
#[derive(Debug)]
pub struct TeammateCollaborationModule;

impl CapabilityModule for TeammateCollaborationModule {
    fn id(&self) -> &'static str {
        "teammate_collaboration"
    }

    fn category(&self) -> CapabilityCategory {
        CapabilityCategory::Orchestration
    }

    fn register(&self, ctx: &mut AssemblyContext<'_>) {
        for primitive in [
            TOOL_LIST_AGENTS,
            TOOL_SEND_MESSAGE,
            TOOL_DRAIN_INBOX,
            TOOL_TEAM_TASK_LIST,
            TOOL_TEAM_TASK_GET,
            TOOL_TEAM_TASK_UPDATE,
        ] {
            ctx.assembler.register(ToolBinding::BuiltIn { primitive });
        }
    }
}

pub mod snapshot;
pub use snapshot::TurnCapabilitySnapshot;

pub use crate::agent::tools_orchestration::{
    intersect_acp_capabilities, intersect_acp_capabilities_detailed,
};
