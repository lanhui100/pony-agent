use super::{SessionStore, Arc, RwLock, ProviderSelectionResolver, ToolExecutor, TurnPlanner, TurnContextBuilder, TurnTelemetryBuilder, ToolSurfacePolicy, AgentRuntime, ProviderRegistryStore, LocalTurnPlanner, DefaultTurnContextBuilder, DefaultTurnTelemetryBuilder};

pub struct AgentRuntimeBuilder {
    sessions: Option<SessionStore>,
    /// W3b：外部注入的**共享**会话存储（优先于自建 `sessions`）。宿主注入后，由本 builder
    /// 注册的 [`HostTurnEngine`] 跑队友 turn 时复用同一份 store ⇒ 队友会话对宿主可见。
    sessions_shared: Option<Arc<RwLock<SessionStore>>>,
    provider_resolver: Option<Box<dyn ProviderSelectionResolver>>,
    tool_executor: Option<Box<dyn ToolExecutor>>,
    workspace_root: Option<std::path::PathBuf>,
    planner: Option<Box<dyn TurnPlanner>>,
    context_builder: Option<Box<dyn TurnContextBuilder>>,
    telemetry_builder: Option<Box<dyn TurnTelemetryBuilder>>,
    /// wave-65 C1：审批挂起可恢复能力位（默认 `false`，仅 TUI 宿主打开）。
    host_approval_resume: bool,
    cooldown_registry: Option<Arc<crate::agent::provider::ProviderCooldownRegistry>>,
    subagent_scope: Option<Arc<crate::agent::subagent_runtime::SubagentRuntimeScope>>,
    cancel_tree: Option<Arc<crate::agent::cancel_tree::CancellationTree>>,
    state_tracker: Option<Arc<crate::agent::agent_state_tracker::AgentStateTracker>>,
    allowed_write_scopes: Option<Vec<String>>,
    tool_surface_policy: Option<ToolSurfacePolicy>,
    session_policies: Option<Arc<pony_tools::governed_executor::SessionPolicyRegistry>>,
    turn_cancellation: Option<Arc<pony_protocol::budget::CancellationToken>>,
    max_tool_followups: Option<usize>,
    max_tokens: Option<u64>,
    sanitize_env: bool,
    execution_policy: Option<pony_protocol::execution_policy::ExecutionPolicy>,
    preset_persona_prompt: Option<Arc<str>>,
    assembled_capabilities: Option<Arc<pony_tools::capabilities::AssembledCapabilities>>,
    team_registry: Option<Arc<crate::agent::orchestration_registry::TeamRegistry>>,
    isolation_scope: Option<Arc<crate::agent::runtime_isolation::RuntimeIsolationScope>>,
    immutable_system_prompt: Option<Arc<str>>,
    unified_hooks: Option<Arc<crate::agent::hook_executors::UnifiedHookDispatcher>>,
}

impl std::fmt::Debug for AgentRuntimeBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentRuntimeBuilder").finish_non_exhaustive()
    }
}


impl AgentRuntimeBuilder {
    pub fn new() -> Self {
        Self {
            sessions: None,
            sessions_shared: None,
            provider_resolver: None,
            tool_executor: None,
            workspace_root: None,
            planner: None,
            context_builder: None,
            telemetry_builder: None,
            host_approval_resume: false,
            cooldown_registry: None,
            subagent_scope: None,
            cancel_tree: None,
            state_tracker: None,
            allowed_write_scopes: None,
            tool_surface_policy: None,
            session_policies: None,
            turn_cancellation: None,
            max_tool_followups: None,
            max_tokens: None,
            sanitize_env: false,
            execution_policy: None,
            preset_persona_prompt: None,
            assembled_capabilities: None,
            team_registry: None,
            isolation_scope: None,
            immutable_system_prompt: None,
            unified_hooks: None,
        }
    }

    pub fn desktop() -> Self {
        Self::new()
    }

    #[must_use]
    pub fn session_store(mut self, sessions: SessionStore) -> Self {
        self.sessions = Some(sessions);
        self
    }

    /// W3b：注入**共享**会话存储（与宿主 control plane 同一 `Arc`）。
    ///
    /// 优先级：本方法注入的 Arc > [`AgentRuntimeBuilder::session_store`] 传入的自有 store >
    /// 默认 `SessionStore::new()`。注入后 `build()` 会把**同一个** Arc 交给注册的
    /// `HostTurnEngine`，队友 turn 的会话落库因此直接可见于宿主 `list_sessions()`。
    #[must_use]
    pub fn shared_session_store(
        mut self,
        sessions: Arc<RwLock<SessionStore>>,
    ) -> Self {
        self.sessions_shared = Some(sessions);
        self
    }

    #[must_use]
    pub fn provider_resolver(
        mut self,
        provider_resolver: Box<dyn ProviderSelectionResolver>,
    ) -> Self {
        self.provider_resolver = Some(provider_resolver);
        self
    }

    #[must_use]
    pub fn tool_executor(mut self, tool_executor: Box<dyn ToolExecutor>) -> Self {
        self.tool_executor = Some(tool_executor);
        self
    }

    #[must_use]
    pub fn planner(mut self, planner: Box<dyn TurnPlanner>) -> Self {
        self.planner = Some(planner);
        self
    }

    #[must_use]
    pub fn context_builder(mut self, context_builder: Box<dyn TurnContextBuilder>) -> Self {
        self.context_builder = Some(context_builder);
        self
    }

    #[must_use]
    pub fn telemetry_builder(mut self, telemetry_builder: Box<dyn TurnTelemetryBuilder>) -> Self {
        self.telemetry_builder = Some(telemetry_builder);
        self
    }

    /// Seeds the workspace root used by the default (governed) tool executor. This does not
    /// select a specific executor: an explicit `tool_executor(...)` override still wins, and the
    /// default engine is `build_governed_executor(Some(root))` (PA-076 runtime switch).
    #[must_use]
    pub fn workspace_root(mut self, workspace_root: impl Into<std::path::PathBuf>) -> Self {
        self.workspace_root = Some(workspace_root.into());
        self
    }

    /// wave-65 C1：打开/关闭「审批（`Approval`）挂起可恢复」能力位。
    ///
    /// 默认 `false` —— 桌面（`src-tauri`）与 CLI 不调用本方法，行为逐字不变（挂起仍
    /// fail-fast `approval_resume_unavailable`）。唯一消费点是 TUI 宿主建栈。
    #[must_use]
    #[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
    pub fn host_approval_resume(mut self, enabled: bool) -> Self {
        self.host_approval_resume = enabled;
        self
    }

    /// P0-C：注入实例级 Provider 冷却注册表。
    #[must_use]
    pub fn cooldown_registry(
        mut self,
        registry: Arc<crate::agent::provider::ProviderCooldownRegistry>,
    ) -> Self {
        self.cooldown_registry = Some(registry);
        self
    }

    /// P0-C：注入实例级子代理并发作用域、级联取消树与状态追踪器。
    #[must_use]
    pub fn subagent_wiring(
        mut self,
        scope: Arc<crate::agent::subagent_runtime::SubagentRuntimeScope>,
        cancel_tree: Arc<crate::agent::cancel_tree::CancellationTree>,
        state_tracker: Arc<crate::agent::agent_state_tracker::AgentStateTracker>,
    ) -> Self {
        self.subagent_scope = Some(scope);
        self.cancel_tree = Some(cancel_tree);
        self.state_tracker = Some(state_tracker);
        self
    }

    #[must_use]
    pub fn allowed_write_scopes(mut self, scopes: Option<Vec<String>>) -> Self {
        self.allowed_write_scopes = scopes;
        self
    }

    #[must_use]
    pub fn tool_surface_policy(mut self, policy: ToolSurfacePolicy) -> Self {
        self.tool_surface_policy = Some(policy);
        self
    }

    #[must_use]
    pub fn session_policies(
        mut self,
        policies: Arc<pony_tools::governed_executor::SessionPolicyRegistry>,
    ) -> Self {
        self.session_policies = Some(policies);
        self
    }

    #[must_use]
    pub fn turn_cancellation(
        mut self,
        token: Option<Arc<pony_protocol::budget::CancellationToken>>,
    ) -> Self {
        self.turn_cancellation = token;
        self
    }

    #[must_use]
    pub fn max_tool_followups(mut self, max_followups: Option<usize>) -> Self {
        self.max_tool_followups = max_followups;
        self
    }

    #[must_use]
    pub fn max_tokens(mut self, max_tokens: Option<u64>) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    /// Wave 1a：显式注入统一执行策略契约（缺省为 `None`，未注入时由单轮 `tool_authorization_mode` 决定 `profile` 且按交互态运行）。
    #[must_use]
    pub fn execution_policy(
        mut self,
        policy: pony_protocol::execution_policy::ExecutionPolicy,
    ) -> Self {
        self.execution_policy = Some(policy);
        self
    }

    /// 注入预设子智能体的追加角色提示词块（永不替换基座安全规则）。
    #[must_use]
    pub fn preset_persona_prompt(mut self, prompt: Option<String>) -> Self {
        self.preset_persona_prompt = prompt.map(Arc::<str>::from);
        self
    }

    /// Wave 3：直接注入已装配的实例级 `AssembledCapabilities`。
    #[must_use]
    pub fn assembled_capabilities(
        mut self,
        assembled: Arc<pony_tools::capabilities::AssembledCapabilities>,
    ) -> Self {
        self.assembled_capabilities = Some(assembled);
        self
    }

    /// Wave 3：按标准 `Recipe` 装配实例级能力包并同步注入配方的 `base_policy`。
    pub fn recipe(self, recipe: crate::agent::recipes::Recipe) -> Result<Self, String> {
        let policy = recipe.base_policy.clone();
        self.recipe_with_policy(recipe, policy)
    }

    /// Wave 3：按指定 `Recipe` 与收紧/覆盖后的 `ExecutionPolicy` 装配实例级能力包。
    #[expect(clippy::needless_pass_by_value, reason = "builder API takes owned Recipe by value for ergonomic chaining")]
    pub fn recipe_with_policy(
        mut self,
        recipe: crate::agent::recipes::Recipe,
        policy: pony_protocol::execution_policy::ExecutionPolicy,
    ) -> Result<Self, String> {
        let assembled = recipe.assemble_with_policy(&policy)?;
        self.assembled_capabilities = Some(Arc::new(assembled));
        self.execution_policy = Some(policy);
        Ok(self)
    }

    /// 注入实例级 `TeamRegistry`（多个 `AgentRuntime` 可按需隔离或显式共享）。
    ///
    /// 若此前已调用 [`Self::isolation_scope`]，本调用会同步更新该作用域内的 `team_registry`，
    /// 保证 `runtime.team_registry()` 与 `runtime.isolation_scope().team_registry` 始终一致。
    #[must_use]
    pub fn team_registry(
        mut self,
        registry: Arc<crate::agent::orchestration_registry::TeamRegistry>,
    ) -> Self {
        if let Some(scope) = self.isolation_scope.take() {
            let updated = (*scope).clone().with_team_registry(Arc::clone(&registry));
            self.isolation_scope = Some(Arc::new(updated));
        }
        self.team_registry = Some(registry);
        self
    }

    /// 注入完整的实例级运行时隔离作用域（同时将 `team_registry` 对齐至该作用域）。
    #[must_use]
    pub fn isolation_scope(
        mut self,
        scope: Arc<crate::agent::runtime_isolation::RuntimeIsolationScope>,
    ) -> Self {
        self.team_registry = Some(Arc::clone(&scope.team_registry));
        self.isolation_scope = Some(scope);
        self
    }

    /// 注入不可变系统提示词（锁定 KV Cache 首段 prefix；动态上下文一律经 `BeforeModelCall` Hook append-only 注入）。
    #[must_use]
    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        let text = prompt.into();
        self.immutable_system_prompt = Some(Arc::<str>::from(text));
        self
    }

    /// 注入统一 Hook 调度器（支持 `InProcess` / `RemoteHttp` / `Subprocess`）。
    #[must_use]
    pub fn unified_hooks(
        mut self,
        dispatcher: Arc<crate::agent::hook_executors::UnifiedHookDispatcher>,
    ) -> Self {
        self.unified_hooks = Some(dispatcher);
        self
    }

    #[must_use]
    pub fn enable_env_sanitization(mut self) -> Self {
        self.sanitize_env = true;
        self
    }

    pub fn build(self) -> AgentRuntime {
        // Wave-61 C2：宿主子代理引擎的**唯一**注册点（三条宿主 tauri / non-tauri harness / tui
        // 以及 cli 全部经由本函数建栈，见契约 C2.1）。把注册收敛在这里，宿主侧零改动。
        //
        // 幂等与不阻断：槽是 `OnceLock`（subagent_runtime.rs:37-45），首写者胜、重复注册返回
        // `Err("subagent engine already set")`；`build()` 返回 `AgentRuntime` 而非 `Result`，
        // 故注册失败（含已注册、含 HostTurnEngine 自建栈的嵌套 build）一律忽略，**不** panic、
        // **不**改变返回值。公共 API `set_subagent_engine` / `subagent_engine` 语义不变。
        // W3b：统一得到一个 Arc —— 注入的共享 store 优先，否则把自有 `sessions` 包成 Arc。
        // 该 Arc 同时用于：① 本 runtime 的会话句柄（宿主 control plane 经 `sessions_handle()`
        // 读取）；② 注册给 `HostTurnEngine`（队友 turn 复用同一份 store）。
        let sessions_arc = match (self.sessions_shared, self.sessions) {
            (Some(shared), _) => shared,
            (None, Some(sessions)) => Arc::new(RwLock::new(sessions)),
            (None, None) => Arc::new(RwLock::new(SessionStore::new())),
        };
        ensure_host_subagent_engine(
            self.workspace_root.clone(),
            Some(Arc::clone(&sessions_arc)),
            self.subagent_scope.clone(),
            self.cancel_tree.clone(),
            self.state_tracker.clone(),
            self.cooldown_registry.clone(),
        );
        let shared_authorizations = sessions_arc
            .read()
            .unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            })
            .path_authorizations();
        let mut runtime = AgentRuntime::with_shared_sessions(
            sessions_arc,
            self.provider_resolver
                .unwrap_or_else(|| Box::new(ProviderRegistryStore::new())),
            self.tool_executor.unwrap_or_else(|| {
                if let Some(assembled) = self.assembled_capabilities.as_ref() {
                    Box::new(
                        crate::agent::governed_executor::build_governed_executor_with_capabilities(
                            self.workspace_root.clone(),
                            Some(shared_authorizations),
                            None,
                            self.session_policies.clone(),
                            assembled,
                        ),
                    )
                } else {
                    Box::new(
                        crate::agent::governed_executor::build_governed_executor_with_session_policies(
                            self.workspace_root.clone(),
                            Some(shared_authorizations),
                            None,
                            self.session_policies.clone(),
                        ),
                    )
                }
            }),
            self.planner.unwrap_or_else(|| Box::new(LocalTurnPlanner)),
            self.context_builder
                .unwrap_or_else(|| Box::new(DefaultTurnContextBuilder)),
            self.telemetry_builder
                .unwrap_or_else(|| Box::new(DefaultTurnTelemetryBuilder)),
        );
        let hooks_workspace_root = self.workspace_root.clone();
        runtime.workspace_root = self
            .workspace_root
            .map(|path| path.display().to_string());
        if let Some(root) = hooks_workspace_root.as_deref() {
            runtime.rebind_default_hooks_workspace_root(root);
        }
        // wave-65 C1：能力位透传（默认 `false` ⇒ 既有宿主行为逐字不变）。
        runtime.host_approval_resume = self.host_approval_resume;
        if let Some(cooldown_registry) = self.cooldown_registry {
            runtime.cooldown_registry = cooldown_registry;
        }
        runtime.allowed_write_scopes = self.allowed_write_scopes;
        if let Some(policy) = self.tool_surface_policy {
            runtime.tool_surface_policy = policy;
        }
        runtime.turn_cancellation = self.turn_cancellation;
        let policy_followups = self
            .execution_policy
            .as_ref()
            .and_then(|p| p.budget.max_tool_followups);
        let policy_tokens = self
            .execution_policy
            .as_ref()
            .and_then(|p| p.budget.max_tokens);
        runtime.max_tool_followups = match (self.max_tool_followups, policy_followups) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        runtime.max_tokens = match (self.max_tokens, policy_tokens) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        runtime.sanitize_env = self.sanitize_env;
        runtime.execution_policy = self.execution_policy;
        runtime.preset_persona_prompt = self.preset_persona_prompt;
        if let Some(assembled) = self.assembled_capabilities.as_ref() {
            runtime
                .capability_registry
                .write()
                .expect("capability registry lock poisoned")
                .register_assembled_extensions(assembled);
        }
        runtime.assembled_capabilities = self.assembled_capabilities;
        if let Some(team_registry) = self.team_registry {
            runtime.team_registry = team_registry;
        }
        if let Some(isolation_scope) = self.isolation_scope {
            runtime.team_registry = Arc::clone(&isolation_scope.team_registry);
            runtime.isolation_scope = Some(isolation_scope);
        }
        runtime.immutable_system_prompt = self.immutable_system_prompt;
        if let Some(unified_hooks) = self.unified_hooks {
            runtime.unified_hooks = unified_hooks;
        }
        runtime
    }
}


impl Default for AgentRuntimeBuilder {
    fn default() -> Self {
        Self::new()
    }
}


#[derive(Debug)]
pub struct DesktopRuntimePreset;


impl DesktopRuntimePreset {
    pub fn builder() -> AgentRuntimeBuilder {
        AgentRuntimeBuilder::desktop()
    }

    pub fn build() -> AgentRuntime {
        Self::builder().build()
    }
}

/// Wave-61 C2：把宿主子代理引擎（[`HostTurnEngine`]）幂等注册进进程级槽。
///
/// 语义约束（契约 C2.2）：
/// - 传**本 builder 的** `workspace_root`（`with_workspace_root`），满足 wave-58 F1-5「子代理必须
///   以父会话工作区根建栈」；`None` 时引擎按其既有规则回落 `compute_default_workspace_root()`。
/// - 槽已接线（含本进程内更早的 `build()`、或测试/宿主经公开 API 显式注入）时**不覆盖**，
///   首写者胜是该 `OnceLock` 的既定语义。
/// - 注册失败（`Err("subagent engine already set")` 等）一律忽略：`build()` 不返回 `Result`，
///   不得 panic、不得改变返回值、不得阻断宿主启动。
/// - W3b：`shared_sessions` = 本 builder 最终使用的会话存储 Arc。首写者胜意味着「先建栈的 runtime」
///   决定队友引擎的共享 store —— 宿主（TUI/tauri/harness/cli）都是首个 builder，因此队友会话
///   落在宿主 store 里；后续嵌套 build（含队友自身建栈）不会覆盖既有引擎。
fn ensure_host_subagent_engine(
    workspace_root: Option<std::path::PathBuf>,
    shared_sessions: Option<Arc<RwLock<SessionStore>>>,
    subagent_scope: Option<Arc<crate::agent::subagent_runtime::SubagentRuntimeScope>>,
    cancel_tree: Option<Arc<crate::agent::cancel_tree::CancellationTree>>,
    state_tracker: Option<Arc<crate::agent::agent_state_tracker::AgentStateTracker>>,
    cooldown_registry: Option<Arc<crate::agent::provider::ProviderCooldownRegistry>>,
) {
    use crate::agent::subagent_runtime::{
        set_subagent_engine, subagent_engine, HostTurnEngine,
    };
    let need_scope_bind = subagent_scope.is_some();
    if !need_scope_bind && subagent_engine().is_some() {
        return;
    }
    let mut engine = HostTurnEngine::new()
        .with_workspace_root(workspace_root)
        .with_shared_sessions(shared_sessions);
    if let Some(scope) = subagent_scope.as_ref() {
        engine = engine.with_scope(Arc::clone(scope));
    }
    if let Some(tree) = cancel_tree {
        engine = engine.with_cancel_tree(tree);
    }
    if let Some(tracker) = state_tracker {
        engine = engine.with_state_tracker(tracker);
    }
    if let Some(cooldown) = cooldown_registry {
        engine = engine.with_cooldown_registry(cooldown);
    }
    let engine = std::sync::Arc::new(engine);
    if let Some(scope) = subagent_scope {
        let engine_cloned = Arc::clone(&engine);
        let engine_dyn: Arc<dyn crate::agent::subagent_runtime::SubagentTurnEngine> = engine_cloned;
        scope.set_engine(engine_dyn);
    }
    if subagent_engine().is_none() {
        let _ = set_subagent_engine(engine);
    }
}
