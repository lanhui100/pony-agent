//! Wave 2：位于 `pony-tools` 层的 10 个内建垂直能力模块（覆盖 35 项内建 primitive）。
//!
//! 其余 12 项编排/ACP 内建 primitive（`FullTeamOrchestrationModule` 11 项 + `AcpDelegateModule` 1 项）
//! 位于 `pony-agent-core/src/agent/capabilities/`，保持严格的单向 crate 分层（零反向依赖）。

use pony_protocol::tool_contract::tool_ids::{
    TOOL_ASK_USER, TOOL_CREATE_GOAL, TOOL_ECHO_INPUT, TOOL_FUZZY_FILE_SEARCH, TOOL_GET_GOAL,
    TOOL_GIT_DIFF_REMOTE, TOOL_JOB_KILL, TOOL_JOB_LIST, TOOL_JOB_OUTPUT, TOOL_JOB_START,
    TOOL_MCP_RESOURCE_READ, TOOL_PLAN_CONTROL, TOOL_PRESENT, TOOL_SKILL_LOAD, TOOL_SPILL_READ,
    TOOL_TIME_NOW, TOOL_TODO_LIST, TOOL_TODO_WRITE, TOOL_TOOL_SEARCH, TOOL_UPDATE_GOAL,
    TOOL_VIEW_IMAGE, TOOL_WEB_FETCH_URL, TOOL_WEB_SEARCH_QUERY, TOOL_WORKSPACE_BATCH,
    TOOL_WORKSPACE_EDIT_FILE, TOOL_WORKSPACE_GATHER_CONTEXT, TOOL_WORKSPACE_GLOB_FILES,
    TOOL_WORKSPACE_LIST_FILES, TOOL_WORKSPACE_PATH_INFO, TOOL_WORKSPACE_READ_DOCUMENT,
    TOOL_WORKSPACE_READ_FILE, TOOL_WORKSPACE_READ_FILE_SEGMENT, TOOL_WORKSPACE_RUN_COMMAND,
    TOOL_WORKSPACE_SEARCH_TEXT, TOOL_WORKSPACE_WRITE_FILE,
};

use super::{AssemblyContext, CapabilityCategory, CapabilityModule, ToolBinding};

/// 工作区只读文件、检索与批处理能力（12 项内建 primitive）。
#[derive(Debug)]
pub struct FsReadModule;

impl CapabilityModule for FsReadModule {
    fn id(&self) -> &'static str {
        "fs_read"
    }

    fn category(&self) -> CapabilityCategory {
        CapabilityCategory::ReadOnly
    }

    fn register(&self, ctx: &mut AssemblyContext<'_>) {
        for primitive in [
            TOOL_WORKSPACE_READ_FILE,
            TOOL_WORKSPACE_READ_FILE_SEGMENT,
            TOOL_WORKSPACE_LIST_FILES,
            TOOL_WORKSPACE_PATH_INFO,
            TOOL_WORKSPACE_SEARCH_TEXT,
            TOOL_WORKSPACE_GLOB_FILES,
            TOOL_FUZZY_FILE_SEARCH,
            TOOL_WORKSPACE_READ_DOCUMENT,
            TOOL_VIEW_IMAGE,
            TOOL_SPILL_READ,
        ] {
            ctx.assembler.register(ToolBinding::BuiltIn { primitive });
        }
        ctx.assembler.register(ToolBinding::Composite {
            primitive: TOOL_WORKSPACE_GATHER_CONTEXT,
        });
        ctx.assembler.register(ToolBinding::Composite {
            primitive: TOOL_WORKSPACE_BATCH,
        });
    }
}

/// 工作区文件写入与编辑能力（2 项内建 primitive）。
#[derive(Debug)]
pub struct FsWriteModule;

impl CapabilityModule for FsWriteModule {
    fn id(&self) -> &'static str {
        "fs_write"
    }

    fn category(&self) -> CapabilityCategory {
        CapabilityCategory::WorkspaceWrite
    }

    fn register(&self, ctx: &mut AssemblyContext<'_>) {
        ctx.assembler.register(ToolBinding::BuiltIn {
            primitive: TOOL_WORKSPACE_WRITE_FILE,
        });
        ctx.assembler.register(ToolBinding::BuiltIn {
            primitive: TOOL_WORKSPACE_EDIT_FILE,
        });
    }
}

/// 内建 Git 只读能力（1 项内建 primitive：`git_diff_remote`）。
#[derive(Debug)]
pub struct GitReadModule;

impl CapabilityModule for GitReadModule {
    fn id(&self) -> &'static str {
        "git_read"
    }

    fn category(&self) -> CapabilityCategory {
        CapabilityCategory::ReadOnly
    }

    fn register(&self, ctx: &mut AssemblyContext<'_>) {
        ctx.assembler.register(ToolBinding::BuiltIn {
            primitive: TOOL_GIT_DIFF_REMOTE,
        });
    }
}

/// Shell 命令与后台作业执行能力（5 项内建 primitive）。
#[derive(Debug)]
pub struct ShellModule;

impl CapabilityModule for ShellModule {
    fn id(&self) -> &'static str {
        "shell"
    }

    fn category(&self) -> CapabilityCategory {
        CapabilityCategory::Execution
    }

    fn register(&self, ctx: &mut AssemblyContext<'_>) {
        for primitive in [
            TOOL_WORKSPACE_RUN_COMMAND,
            TOOL_JOB_START,
            TOOL_JOB_OUTPUT,
            TOOL_JOB_KILL,
            TOOL_JOB_LIST,
        ] {
            ctx.assembler.register(ToolBinding::BuiltIn { primitive });
        }
    }
}

/// 宿主交互提问能力（2 项内建 primitive：`ask_user`、`echo_input`；仅 `Interactive` 宿主挂载）。
#[derive(Debug)]
pub struct AskUserModule;

impl CapabilityModule for AskUserModule {
    fn id(&self) -> &'static str {
        "ask_user"
    }

    fn category(&self) -> CapabilityCategory {
        CapabilityCategory::HostInteraction
    }

    fn register(&self, ctx: &mut AssemblyContext<'_>) {
        ctx.assembler.register(ToolBinding::BuiltIn {
            primitive: TOOL_ASK_USER,
        });
        ctx.assembler.register(ToolBinding::BuiltIn {
            primitive: TOOL_ECHO_INPUT,
        });
    }
}

/// 规划模式退出门禁能力（1 项内建 primitive：`plan_control`；仅 `Interactive` 宿主挂载）。
#[derive(Debug)]
pub struct PlanModeModule;

impl CapabilityModule for PlanModeModule {
    fn id(&self) -> &'static str {
        "plan_mode"
    }

    fn category(&self) -> CapabilityCategory {
        CapabilityCategory::HostInteraction
    }

    fn register(&self, ctx: &mut AssemblyContext<'_>) {
        ctx.assembler.register(ToolBinding::BuiltIn {
            primitive: TOOL_PLAN_CONTROL,
        });
    }
}

/// 目标管理能力（3 项内建 primitive：`create_goal`、`get_goal`、`update_goal`）。
#[derive(Debug)]
pub struct GoalModule;

impl CapabilityModule for GoalModule {
    fn id(&self) -> &'static str {
        "goal"
    }

    fn category(&self) -> CapabilityCategory {
        CapabilityCategory::Utility
    }

    fn register(&self, ctx: &mut AssemblyContext<'_>) {
        for primitive in [TOOL_CREATE_GOAL, TOOL_GET_GOAL, TOOL_UPDATE_GOAL] {
            ctx.assembler.register(ToolBinding::BuiltIn { primitive });
        }
    }
}

/// 待办清单能力（2 项内建 primitive：`todo_write`、`todo_list`；只读配方物理不挂载）。
#[derive(Debug)]
pub struct TodoModule;

impl CapabilityModule for TodoModule {
    fn id(&self) -> &'static str {
        "todo"
    }

    fn category(&self) -> CapabilityCategory {
        CapabilityCategory::WorkspaceWrite
    }

    fn register(&self, ctx: &mut AssemblyContext<'_>) {
        ctx.assembler.register(ToolBinding::BuiltIn {
            primitive: TOOL_TODO_WRITE,
        });
        ctx.assembler.register(ToolBinding::BuiltIn {
            primitive: TOOL_TODO_LIST,
        });
    }
}

/// 网络检索与抓取能力（2 项内建 primitive：`web_fetch_url`、`web_search_query`）。
#[derive(Debug)]
pub struct WebModule;

impl CapabilityModule for WebModule {
    fn id(&self) -> &'static str {
        "web"
    }

    fn category(&self) -> CapabilityCategory {
        CapabilityCategory::Network
    }

    fn register(&self, ctx: &mut AssemblyContext<'_>) {
        ctx.assembler.register(ToolBinding::BuiltIn {
            primitive: TOOL_WEB_FETCH_URL,
        });
        ctx.assembler.register(ToolBinding::BuiltIn {
            primitive: TOOL_WEB_SEARCH_QUERY,
        });
    }
}

/// 核心基础工具能力（5 项内建 primitive：`time_now`、`present`、`skill_load`、`mcp_resource_read`、`tool_search`）。
#[derive(Debug)]
pub struct CoreUtilityModule;

impl CapabilityModule for CoreUtilityModule {
    fn id(&self) -> &'static str {
        "core_utility"
    }

    fn category(&self) -> CapabilityCategory {
        CapabilityCategory::Utility
    }

    fn register(&self, ctx: &mut AssemblyContext<'_>) {
        for primitive in [TOOL_TIME_NOW, TOOL_PRESENT, TOOL_SKILL_LOAD] {
            ctx.assembler.register(ToolBinding::BuiltIn { primitive });
        }
        ctx.assembler.register(ToolBinding::DeferredBuiltIn {
            primitive: TOOL_MCP_RESOURCE_READ,
        });
        ctx.assembler.register(ToolBinding::DeferredBuiltIn {
            primitive: TOOL_TOOL_SEARCH,
        });
    }
}
