//! Wave 2：`Recipe` 显式配方契约与 5 标准配方 × 15 垂直能力模块矩阵（§3.3.1）。
//!
//! 纯模块级挂载，无行内特例：
//! - `interactive_full`：Desktop / TUI / HTTP SSE / ACP Server（全量 47 项内建 primitive，零重叠）
//! - `headless_readonly`：CLI 只读 / PR Review（含 `GitReadExtensions` + `ReadOnlySubagent` + `Goal`）
//! - `headless_workspace_write`：CLI 工作区读写 / 自动修复（支持 `--permission-mode full-access` 覆写 `profile`）
//! - `background_worker`：后台子智能体（工作区读写，无递归编排/ACP/交互提问）
//! - `readonly_auditor`：只读审计子智能体（含 `GitReadExtensions`，无写/Shell/编排/Web/MCP）

use pony_protocol::execution_policy::{ExecutionPolicy, PermissionProfile};
use pony_tools::capabilities::builtin::{
    AskUserModule, CoreUtilityModule, FsReadModule, FsWriteModule, GitReadModule, GoalModule,
    PlanModeModule, ShellModule, TodoModule, WebModule,
};
use pony_tools::capabilities::git_read_extensions::GitReadExtensionsModule;
use pony_tools::capabilities::mcp_overlay::McpOverlayModule;
use pony_tools::capabilities::{AgentAssembler, AssembledCapabilities, CapabilityModule};

use crate::agent::capabilities::{
    AcpDelegateModule, FullTeamOrchestrationModule, ReadOnlySubagentModule, TeammateCollaborationModule,
};

/// 15 个垂直能力模块枚举（§3.3.1）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ModuleId {
    FsRead,
    FsWrite,
    GitRead,
    GitReadExtensions,
    Shell,
    AskUser,
    PlanMode,
    Goal,
    Todo,
    Web,
    CoreUtility,
    ReadOnlySubagent,
    FullTeamOrchestration,
    TeammateCollaboration,
    AcpDelegate,
    McpOverlay,
}

impl ModuleId {
    /// 返回对应的静态模块实现引用。
    #[must_use]
    pub fn as_module(self) -> &'static dyn CapabilityModule {
        static FS_READ: FsReadModule = FsReadModule;
        static FS_WRITE: FsWriteModule = FsWriteModule;
        static GIT_READ: GitReadModule = GitReadModule;
        static GIT_READ_EXT: GitReadExtensionsModule = GitReadExtensionsModule;
        static SHELL: ShellModule = ShellModule;
        static ASK_USER: AskUserModule = AskUserModule;
        static PLAN_MODE: PlanModeModule = PlanModeModule;
        static GOAL: GoalModule = GoalModule;
        static TODO: TodoModule = TodoModule;
        static WEB: WebModule = WebModule;
        static CORE_UTILITY: CoreUtilityModule = CoreUtilityModule;
        static READONLY_SUBAGENT: ReadOnlySubagentModule = ReadOnlySubagentModule;
        static FULL_TEAM: FullTeamOrchestrationModule = FullTeamOrchestrationModule;
        static TEAMMATE_COLLABORATION: TeammateCollaborationModule = TeammateCollaborationModule;
        static ACP_DELEGATE: AcpDelegateModule = AcpDelegateModule;
        static MCP_OVERLAY: McpOverlayModule = McpOverlayModule;

        match self {
            Self::FsRead => &FS_READ,
            Self::FsWrite => &FS_WRITE,
            Self::GitRead => &GIT_READ,
            Self::GitReadExtensions => &GIT_READ_EXT,
            Self::Shell => &SHELL,
            Self::AskUser => &ASK_USER,
            Self::PlanMode => &PLAN_MODE,
            Self::Goal => &GOAL,
            Self::Todo => &TODO,
            Self::Web => &WEB,
            Self::CoreUtility => &CORE_UTILITY,
            Self::ReadOnlySubagent => &READONLY_SUBAGENT,
            Self::FullTeamOrchestration => &FULL_TEAM,
            Self::AcpDelegate => &ACP_DELEGATE,
            Self::McpOverlay => &MCP_OVERLAY,
            Self::TeammateCollaboration => &TEAMMATE_COLLABORATION,
        }
    }
}

/// 显式可编译的 Agent 能力配方。
#[derive(Clone, Debug)]
pub struct Recipe {
    pub id: &'static str,
    pub modules: &'static [ModuleId],
    pub base_policy: ExecutionPolicy,
}

const INTERACTIVE_FULL_MODULES: &[ModuleId] = &[
    ModuleId::FsRead,
    ModuleId::FsWrite,
    ModuleId::GitRead,
    ModuleId::Shell,
    ModuleId::AskUser,
    ModuleId::PlanMode,
    ModuleId::Goal,
    ModuleId::Todo,
    ModuleId::Web,
    ModuleId::CoreUtility,
    ModuleId::FullTeamOrchestration,
    ModuleId::AcpDelegate,
    ModuleId::McpOverlay,
];

const HEADLESS_READONLY_MODULES: &[ModuleId] = &[
    ModuleId::FsRead,
    ModuleId::GitRead,
    ModuleId::GitReadExtensions,
    ModuleId::Goal,
    ModuleId::CoreUtility,
    ModuleId::ReadOnlySubagent,
    ModuleId::McpOverlay,
];

const HEADLESS_WORKSPACE_WRITE_MODULES: &[ModuleId] = &[
    ModuleId::FsRead,
    ModuleId::FsWrite,
    ModuleId::GitRead,
    ModuleId::Shell,
    ModuleId::Goal,
    ModuleId::Todo,
    ModuleId::Web,
    ModuleId::CoreUtility,
    ModuleId::FullTeamOrchestration,
    ModuleId::McpOverlay,
];

const BACKGROUND_WORKER_MODULES: &[ModuleId] = &[
    ModuleId::FsRead,
    ModuleId::FsWrite,
    ModuleId::GitRead,
    ModuleId::Shell,
    ModuleId::Goal,
    ModuleId::Todo,
    ModuleId::Web,
    ModuleId::CoreUtility,
    ModuleId::McpOverlay,
];

/// 无头业务服务零工具配方：不挂载任何 coding/fs/git/shell/team 内建模块，仅保留纯微内核。
const HEADLESS_SERVICE_MODULES: &[ModuleId] = &[];

const READONLY_AUDITOR_MODULES: &[ModuleId] = &[
    ModuleId::FsRead,
    ModuleId::GitRead,
    ModuleId::GitReadExtensions,
    ModuleId::CoreUtility,
];

const TEAMMATE_WORKER_MODULES: &[ModuleId] = &[
    ModuleId::FsRead,
    ModuleId::FsWrite,
    ModuleId::GitRead,
    ModuleId::Shell,
    ModuleId::Goal,
    ModuleId::Todo,
    ModuleId::Web,
    ModuleId::CoreUtility,
    ModuleId::TeammateCollaboration,
    ModuleId::McpOverlay,
];

const TEAMMATE_READONLY_AUDITOR_MODULES: &[ModuleId] = &[
    ModuleId::FsRead,
    ModuleId::GitRead,
    ModuleId::GitReadExtensions,
    ModuleId::CoreUtility,
    ModuleId::TeammateCollaboration,
];

impl Recipe {
    /// Desktop / TUI / HTTP SSE / ACP Server 全量交互配方（47 项内建 primitive，零重叠）。
    #[must_use]
    pub fn interactive_full() -> Self {
        Self {
            id: "interactive_full",
            modules: INTERACTIVE_FULL_MODULES,
            base_policy: ExecutionPolicy::interactive_default(),
        }
    }

    /// CLI 只读 / PR Review 配方（含 `GitReadExtensions` + `ReadOnlySubagent`）。
    #[must_use]
    pub fn headless_readonly() -> Self {
        Self {
            id: "headless_readonly",
            modules: HEADLESS_READONLY_MODULES,
            base_policy: ExecutionPolicy::non_interactive(PermissionProfile::ReadOnly),
        }
    }

    /// CLI 工作区读写 / 自动修复配方。
    #[must_use]
    pub fn headless_workspace_write() -> Self {
        Self {
            id: "headless_workspace_write",
            modules: HEADLESS_WORKSPACE_WRITE_MODULES,
            base_policy: ExecutionPolicy::non_interactive(PermissionProfile::WorkspaceWrite),
        }
    }

    /// 后台工作子智能体配方。
    #[must_use]
    pub fn background_worker() -> Self {
        Self {
            id: "background_worker",
            modules: BACKGROUND_WORKER_MODULES,
            base_policy: ExecutionPolicy::non_interactive(PermissionProfile::WorkspaceWrite),
        }
    }

    /// 纯微内核无头服务配方（零内建 coding/fs/git/shell 工具，不要求 `workspace_root`）。
    ///
    /// 面向宿主直连挂载或 `pony-workflow` 业务节点场景：业务工具与提示词增量由外部 MCP / Hook 注入。
    #[must_use]
    pub fn headless_service() -> Self {
        Self {
            id: "headless_service",
            modules: HEADLESS_SERVICE_MODULES,
            base_policy: ExecutionPolicy::non_interactive(PermissionProfile::ReadOnly),
        }
    }

    /// 只读审计子智能体配方。
    #[must_use]
    pub fn readonly_auditor() -> Self {
        Self {
            id: "readonly_auditor",
            modules: READONLY_AUDITOR_MODULES,
            base_policy: ExecutionPolicy::non_interactive(PermissionProfile::ReadOnly),
        }
    }

    /// Wave 5：将既有 `SessionRolePreset` 映射至对应标准配方。
    #[must_use]
    pub fn from_role_preset(
        preset: pony_tools::governed_executor::SessionRolePreset,
    ) -> Self {
        match preset {
            pony_tools::governed_executor::SessionRolePreset::Interactive => {
                Self::interactive_full()
            }
            pony_tools::governed_executor::SessionRolePreset::BackgroundWorker => {
                Self::background_worker()
            }
            pony_tools::governed_executor::SessionRolePreset::ReadOnlyAuditor => {
                Self::readonly_auditor()
            }
        }
    }

    /// Wave 5：按子智能体角色预设与已收紧的 `ExecutionPolicy` 选择最小能力配方（单调收紧）。
    /// 只要生效策略为 `ReadOnly` 或显式指定 `ReadOnlyAuditor`，一律落入 `Recipe::readonly_auditor()`。
    #[must_use]
    pub fn for_subagent(
        role_preset: Option<pony_tools::governed_executor::SessionRolePreset>,
        effective_policy: &ExecutionPolicy,
    ) -> Self {
        if effective_policy.profile == PermissionProfile::ReadOnly
            || matches!(
                role_preset,
                Some(pony_tools::governed_executor::SessionRolePreset::ReadOnlyAuditor)
            )
        {
            Self::readonly_auditor()
        } else {
            Self::background_worker()
        }
    }

    /// 队友回合专用配方：在最小子智能体能力面之上额外挂载 `TeammateCollaboration`
    /// （`list_agents` / `send_message` / `drain_inbox` / `team_task_list` / `team_task_get` / `team_task_update`），
    /// 保证队友可认领任务并向 Lead 回报，同时仍严禁嵌套派生。
    #[must_use]
    pub fn for_teammate(
        role_preset: Option<pony_tools::governed_executor::SessionRolePreset>,
        effective_policy: &ExecutionPolicy,
    ) -> Self {
        if effective_policy.profile == PermissionProfile::ReadOnly
            || matches!(
                role_preset,
                Some(pony_tools::governed_executor::SessionRolePreset::ReadOnlyAuditor)
            )
        {
            Self {
                id: "teammate_readonly_auditor",
                modules: TEAMMATE_READONLY_AUDITOR_MODULES,
                base_policy: ExecutionPolicy::non_interactive(PermissionProfile::ReadOnly),
            }
        } else {
            Self {
                id: "teammate_worker",
                modules: TEAMMATE_WORKER_MODULES,
                base_policy: ExecutionPolicy::non_interactive(PermissionProfile::WorkspaceWrite),
            }
        }
    }

    /// 全部 5 个标准配方（便于契约门禁遍历验证）。
    #[must_use]
    pub fn all_standard() -> [Self; 5] {
        [
            Self::interactive_full(),
            Self::headless_readonly(),
            Self::headless_workspace_write(),
            Self::background_worker(),
            Self::readonly_auditor(),
        ]
    }

    /// 配方是否挂载指定模块。
    #[must_use]
    pub fn has_module(&self, module: ModuleId) -> bool {
        self.modules.contains(&module)
    }

    /// 使用配方自身的 `base_policy` 进行装配。
    pub fn assemble(&self) -> Result<AssembledCapabilities, String> {
        self.assemble_with_policy(&self.base_policy)
    }

    /// 使用指定执行策略进行装配（例如 CLI `--permission-mode full-access` 覆写 `profile`）。
    pub fn assemble_with_policy(
        &self,
        policy: &ExecutionPolicy,
    ) -> Result<AssembledCapabilities, String> {
        let module_refs: Vec<&dyn CapabilityModule> =
            self.modules.iter().map(|id| id.as_module()).collect();
        AgentAssembler::assemble(self.id, policy, &module_refs)
    }
}
