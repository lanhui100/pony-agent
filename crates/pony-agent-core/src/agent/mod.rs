pub use pony_protocol::agent_state;
pub use pony_protocol::attention;
pub mod agent_state_tracker;
pub mod cancel_tree;
pub mod mailbox;
pub mod priority_queue;
pub use pony_tools::app_settings;
pub use pony_tools::ask_control;
pub use pony_storage::ask_persistence;
pub use pony_storage::session_lru;
pub use pony_storage::storage_port;
pub use pony_tools::attachment_import;
pub use pony_protocol::budget;
pub mod capabilities;
pub use pony_tools::capability_bridge;
pub mod recipes;
pub use pony_tools::child_dispatch;
pub use pony_provider::compression;
pub use pony_provider::config;
pub use pony_provider::delegation as provider_delegation;
pub mod context;
pub(crate) mod context_compaction_prefix;
pub use pony_tools::system_prompt_template;
pub(crate) mod turn_prompt_content;
pub(crate) mod volatile_reminder_diff;
pub(crate) mod context_window;
pub mod control_plane;
pub mod cost;
pub use pony_tools::dispatcher;
pub use pony_tools::dispatcher_composites;
pub use pony_tools::document_conversion;
pub use pony_protocol::error_code;
pub use pony_protocol::event_bus;
pub use pony_tools::execution_control;
pub use pony_observability::flight_recorder;
pub use pony_storage::frontend_diagnostics;
pub use pony_tools::git_search;
pub use pony_tools::harness_mode;
pub use pony_tools::minimal_prompt;
pub(crate) mod minimal_mode;
pub use pony_storage::goal;
pub use pony_storage::goal_command;
pub use pony_storage::goal_lease;
pub use pony_storage::goal_wrapup;
pub mod graph;
/// 生产工具执行器装配门面：在 `pony_tools::governed_executor` 基础上显式注入
/// `CoreOrchestrationBridge` 与会话级 git 身份提供器。
pub mod governed_executor {
    use crate::agent::dispatcher_composites::GovernedToolExecutor;
    pub use pony_tools::governed_executor::{
        GovernedPolicyEvaluator, GovernedRouterHooks, LegacyCompatiblePolicyEvaluator,
        SessionPolicyRegistry, SessionRolePreset, SessionToolPolicy,
    };

    fn core_router_hooks() -> GovernedRouterHooks {
        GovernedRouterHooks {
            orchestration_bridge: Some(std::sync::Arc::new(
                crate::agent::tools_orchestration::CoreOrchestrationBridge,
            )),
            git_identity_provider: Some(std::sync::Arc::new(
                crate::agent::teammate_identity::git_identity_env_for_session,
            )),
        }
    }

    pub fn build_governed_executor(
        workspace_root: Option<std::path::PathBuf>,
        authorize_store: Option<std::sync::Arc<crate::agent::path_permission::AuthorizeStore>>,
    ) -> GovernedToolExecutor {
        build_governed_executor_full(workspace_root, authorize_store, None)
    }

    pub fn build_governed_executor_with_sandbox_backend(
        workspace_root: Option<std::path::PathBuf>,
        authorize_store: Option<std::sync::Arc<crate::agent::path_permission::AuthorizeStore>>,
        sandbox_override: Option<std::sync::Arc<dyn crate::agent::tool_runtime::SandboxBackend>>,
    ) -> GovernedToolExecutor {
        build_governed_executor_full(workspace_root, authorize_store, sandbox_override)
    }

    pub fn build_governed_executor_full(
        workspace_root: Option<std::path::PathBuf>,
        authorize_store: Option<std::sync::Arc<crate::agent::path_permission::AuthorizeStore>>,
        sandbox_override: Option<std::sync::Arc<dyn crate::agent::tool_runtime::SandboxBackend>>,
    ) -> GovernedToolExecutor {
        build_governed_executor_with_session_policies(
            workspace_root,
            authorize_store,
            sandbox_override,
            None,
        )
    }

    pub fn build_governed_executor_with_capabilities(
        workspace_root: Option<std::path::PathBuf>,
        authorize_store: Option<std::sync::Arc<crate::agent::path_permission::AuthorizeStore>>,
        sandbox_override: Option<std::sync::Arc<dyn crate::agent::tool_runtime::SandboxBackend>>,
        session_policies: Option<std::sync::Arc<SessionPolicyRegistry>>,
        assembled: &pony_tools::capabilities::AssembledCapabilities,
    ) -> GovernedToolExecutor {
        pony_tools::governed_executor::build_governed_executor_with_capabilities(
            workspace_root,
            authorize_store,
            sandbox_override,
            session_policies,
            core_router_hooks(),
            assembled,
        )
    }

    pub fn build_governed_executor_with_session_policies(
        workspace_root: Option<std::path::PathBuf>,
        authorize_store: Option<std::sync::Arc<crate::agent::path_permission::AuthorizeStore>>,
        sandbox_override: Option<std::sync::Arc<dyn crate::agent::tool_runtime::SandboxBackend>>,
        session_policies: Option<std::sync::Arc<SessionPolicyRegistry>>,
    ) -> GovernedToolExecutor {
        build_governed_executor_with_hooks(
            workspace_root,
            authorize_store,
            sandbox_override,
            session_policies,
            GovernedRouterHooks::default(),
        )
    }

    /// 装配治理执行器，并对未显式指定的钩子槽位自动回填核心编排桥与队友 git 身份提供器。
    pub fn build_governed_executor_with_hooks(
        workspace_root: Option<std::path::PathBuf>,
        authorize_store: Option<std::sync::Arc<crate::agent::path_permission::AuthorizeStore>>,
        sandbox_override: Option<std::sync::Arc<dyn crate::agent::tool_runtime::SandboxBackend>>,
        session_policies: Option<std::sync::Arc<SessionPolicyRegistry>>,
        mut hooks: GovernedRouterHooks,
    ) -> GovernedToolExecutor {
        crate::agent::orchestration::ensure_job_settlement_bridge_installed();
        let defaults = core_router_hooks();
        if hooks.orchestration_bridge.is_none() {
            hooks.orchestration_bridge = defaults.orchestration_bridge;
        }
        if hooks.git_identity_provider.is_none() {
            hooks.git_identity_provider = defaults.git_identity_provider;
        }
        pony_tools::governed_executor::build_governed_executor_with_hooks(
            workspace_root,
            authorize_store,
            sandbox_override,
            session_policies,
            hooks,
        )
    }
}
pub mod headless;
pub use pony_tools::hook_commands;
pub mod hook_executors;
pub use pony_protocol::hooks;
pub use pony_protocol::unified_hooks;
pub use pony_tools::image_artifact;
pub use pony_protocol::input;
pub use pony_tools::instruction_touch;
pub mod jobs {
    pub use pony_tools::jobs::*;

    pub fn job_start(args: pony_tools::jobs::JobStartArgs) -> Result<pony_tools::jobs::JobStartResult, String> {
        pony_tools::jobs::job_start(args)
    }

    pub fn job_start_scoped(
        args: pony_tools::jobs::JobStartArgs,
        default_cwd: Option<&std::path::Path>,
        owner_session: Option<&str>,
    ) -> Result<pony_tools::jobs::JobStartResult, String> {
        let git_env = crate::agent::teammate_identity::git_identity_env_for_session(owner_session);
        crate::agent::orchestration::ensure_job_settlement_bridge_installed();
        pony_tools::jobs::job_start_scoped_with_env(args, default_cwd, owner_session, &git_env)
    }
}
pub use pony_tools::lsp;
pub use pony_tools::parallel_tools;
pub use pony_tools::patch;
pub mod pipeline;
pub use pony_tools::mcp_client;
pub use pony_tools::mcp_config;
pub use pony_tools::mcp_resources;
pub use pony_protocol::metrics_snapshot;
pub use pony_protocol::delegation;
pub mod model_selection;
pub use model_selection::{ModelSelection, ModelSelectionState, SessionModelSelectionRegistry};
pub use pony_provider::model_window;
pub mod orchestration;
pub mod orchestration_registry;
pub mod runtime_isolation;
pub mod history_agents;
pub use pony_observability::otel;
pub mod planner;
pub use pony_tools::plugin_host;
pub use pony_tools::exit_plan_mode;
pub use pony_tools::autonomy_mode;
pub use pony_tools::plan_mode;
pub use pony_observability::ponysentry;
pub use pony_tools::path_permission;
pub use pony_protocol::present;
pub use pony_tools::process;
pub use pony_storage::projection;
pub use pony_provider::provider;
pub mod recovery;
pub use pony_provider::retry;
pub use pony_storage::retry_projection;
pub mod runtime;
pub use pony_provider::runtime_helper;
pub use pony_tools::rule_sandbox;
pub use pony_tools::sandbox;
pub use pony_tools::search;
pub use pony_provider::secret_store;
pub use pony_storage::session;
pub use pony_tools::skill_body;
pub mod skill_invocation;
pub use pony_storage::sqlite_session;
pub use pony_storage::verify_session_db_readable;
pub use pony_protocol::spill;
pub(crate) mod session_prefix_freeze;
mod subagent_fork;
pub mod subagent_runtime;
mod subagent_worker_reaper;
pub mod subagent_preset;
pub mod sse_adapter;
pub mod star_node;
pub use pony_tools::stop_escalation;
pub use pony_protocol::stop_sequence;
pub use pony_protocol::telemetry;
pub mod teammate_identity;
pub use pony_tools::terminal;
pub use pony_storage::todo;
pub use pony_tools::tool_runtime;
pub use pony_protocol::tool_pruner;
pub use pony_tools::tool_search_elevation;
pub mod tools;
pub use pony_storage::trace_persistence;
pub mod tui_preferences;
pub use pony_protocol::turn_event;
pub mod turn_flow;
pub(crate) mod turn_flow_otel;
pub mod turn_flow_registry;
pub mod updater;
pub use pony_storage::usage_governance;
pub use pony_storage::usage_ledger;
pub use pony_tools::web_access;
pub use pony_tools::workspace;
pub use pony_tools::workspace_hotloader;
pub(crate) mod tools_orchestration;

#[cfg(test)]
#[path = "history_agents_tests.rs"]
mod history_agents_tests;
