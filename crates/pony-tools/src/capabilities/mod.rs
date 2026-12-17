//! Wave 2：垂直能力包（`CapabilityModule`）与实例级工具面装配器（`AgentAssembler`）。
//!
//! 关键架构不变量（§3.2）：
//! 1. **先全量定胜者，再子集裁剪（H1/N1）**：`AgentAssembler` 始终基于全量 47 项
//!    `ToolRegistrySnapshot::builtin()`（槽位序）与 `builtin_tools()`（定义序）做过滤，
//!    绝不调用 `from_builtin_definitions(subset)` 重算胜者或暴露位，杜绝 `Run -> time_now` 漂移；
//! 2. **跨模块原语唯一性校验**：若多个模块声明重复的内建 primitive，装配期直接返回 `Err`；
//! 3. **动态扩展身份契约**：`RecipeExtension` 必须使用 `ToolDescriptorSource::Dynamic`、
//!    `dynamic:` 前缀、`source_id != "builtin-tools"`，且 `model_name` 不得与内建名或保留别名冲突；
//! 4. **复合工具子权限动态派生**：`workspace_batch` / `workspace_gather_context` 的只读子权限集由
//!    `active_primitives ∩ READ_ONLY_PRIMITIVES` 动态计算，不再使用静态写死切片。

pub mod builtin;
pub mod git_read_extensions;
pub mod mcp_overlay;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use pony_protocol::execution_policy::ExecutionPolicy;
use pony_protocol::tool_contract::{ToolDescriptor, ToolDescriptorSource, ToolRegistrySnapshot};
use serde_json::Value;

use crate::dispatcher::PermissionDecision;
use crate::tool_runtime::PrimitiveToolHandler;
use crate::tools::{builtin_tools, ToolDefinition};

/// 能力模块分类。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CapabilityCategory {
    ReadOnly,
    WorkspaceWrite,
    Execution,
    Orchestration,
    HostInteraction,
    Network,
    Utility,
    Overlay,
}

/// 能力模块向 `AgentAssembler` 注册的工具绑定。
pub enum ToolBinding {
    /// 普通内建工具：由 `ToolRegistrySnapshot::builtin()` 继承权威描述符，运行时绑定内建 handler。
    BuiltIn { primitive: &'static str },
    /// 复合内建工具（`workspace_batch` / `workspace_gather_context`）：
    /// 子工具只读权限集由装配器从 `active_primitives ∩ READ_ONLY_PRIMITIVES` 动态派生。
    Composite { primitive: &'static str },
    /// 延迟/注册表托管内建工具（`TOOL_MCP_RESOURCE_READ`、`TOOL_TOOL_SEARCH`）：
    /// 由运行时 `ToolRouter` 内部转交 deferred handler / 能力注册表托管。
    DeferredBuiltIn { primitive: &'static str },
    /// Recipe 专属扩展工具（不进 47 项内建冻结表；须遵守 `Dynamic` 身份规范）。
    RecipeExtension {
        descriptor: Box<ToolDescriptor>,
        handler: Arc<dyn PrimitiveToolHandler>,
    },
}

/// 运行期策略钩子评估上下文。
#[derive(Clone, Debug)]
pub struct PolicyEvalContext<'a> {
    pub descriptor: &'a ToolDescriptor,
    pub policy: Option<&'a ExecutionPolicy>,
    pub session_id: Option<&'a str>,
    pub workspace_root: Option<&'a str>,
    pub arguments: &'a Value,
}

/// 模块随能力注入的运行期策略钩子（如 `PathGuardHook`、`PlanModeWriteHook`）。
pub trait PolicyHook: Send + Sync + std::fmt::Debug {
    fn id(&self) -> &'static str;
    fn evaluate(&self, ctx: &PolicyEvalContext<'_>) -> Option<PermissionDecision>;
}

/// 装配期上下文：透传配方 ID、基础策略与唯一装配器引用。
pub struct AssemblyContext<'a> {
    pub recipe_id: &'static str,
    pub policy: &'a ExecutionPolicy,
    pub assembler: &'a mut AgentAssembler,
}

/// 垂直能力模块契约。
pub trait CapabilityModule: Send + Sync {
    fn id(&self) -> &'static str;
    fn category(&self) -> CapabilityCategory;
    fn register(&self, ctx: &mut AssemblyContext<'_>);
    fn policy_hooks(&self, _policy: &ExecutionPolicy) -> Vec<Arc<dyn PolicyHook>> {
        Vec::new()
    }
}

/// 装配器最终产物：实例级快照、模型工具面（定义序）、活跃原语集、扩展 handler 与策略钩子。
pub struct AssembledCapabilities {
    pub recipe_id: &'static str,
    pub mounted_modules: BTreeSet<String>,
    pub snapshot: ToolRegistrySnapshot,
    pub model_tools: Vec<ToolDefinition>,
    pub active_primitives: BTreeSet<String>,
    pub composite_primitives: BTreeSet<String>,
    pub deferred_primitives: BTreeSet<String>,
    pub extension_handlers: BTreeMap<String, Arc<dyn PrimitiveToolHandler>>,
    pub policy_hooks: Vec<Arc<dyn PolicyHook>>,
}


impl std::fmt::Debug for ToolBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BuiltIn { primitive } => f.debug_struct("BuiltIn").field("primitive", primitive).finish(),
            Self::Composite { primitive } => f.debug_struct("Composite").field("primitive", primitive).finish(),
            Self::DeferredBuiltIn { primitive } => f.debug_struct("DeferredBuiltIn").field("primitive", primitive).finish(),
            Self::RecipeExtension { descriptor, .. } => f
                .debug_struct("RecipeExtension")
                .field("descriptor_id", &descriptor.identity.descriptor_id)
                .finish_non_exhaustive(),
        }
    }
}

impl std::fmt::Debug for AssemblyContext<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssemblyContext")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for AgentAssembler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentAssembler")
            .field("builtin_count", &self.builtin_primitives.len())
            .field("extension_count", &self.extensions.len())
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for AssembledCapabilities {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssembledCapabilities")
            .field("recipe_id", &self.recipe_id)
            .field("snapshot_id", &self.snapshot.snapshot_id)
            .field("descriptor_count", &self.snapshot.descriptors.len())
            .field("model_tool_count", &self.model_tools.len())
            .field("active_primitives", &self.active_primitives)
            .field("composite_primitives", &self.composite_primitives)
            .field("deferred_primitives", &self.deferred_primitives)
            .field(
                "extension_handler_ids",
                &self.extension_handlers.keys().collect::<Vec<_>>(),
            )
            .field("policy_hook_count", &self.policy_hooks.len())
            .finish_non_exhaustive()
    }
}

/// 实例级工具面装配器。
#[derive(Default)]
pub struct AgentAssembler {
    builtin_primitives: Vec<&'static str>,
    seen_builtins: BTreeSet<&'static str>,
    duplicate_builtins: Vec<(&'static str, &'static str)>,
    composite_primitives: BTreeSet<String>,
    deferred_primitives: BTreeSet<String>,
    extensions: Vec<(ToolDescriptor, Arc<dyn PrimitiveToolHandler>)>,
    current_module_id: &'static str,
}

impl AgentAssembler {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 供 `CapabilityModule::register` 调用，登记单条工具绑定。
    pub fn register(&mut self, binding: ToolBinding) {
        match binding {
            ToolBinding::BuiltIn { primitive } => self.record_builtin(primitive),
            ToolBinding::Composite { primitive } => {
                self.record_builtin(primitive);
                self.composite_primitives.insert(primitive.to_string());
            }
            ToolBinding::DeferredBuiltIn { primitive } => {
                self.record_builtin(primitive);
                self.deferred_primitives.insert(primitive.to_string());
            }
            ToolBinding::RecipeExtension {
                descriptor,
                handler,
            } => {
                self.extensions.push((*descriptor, handler));
            }
        }
    }

    fn record_builtin(&mut self, primitive: &'static str) {
        if !self.seen_builtins.insert(primitive) {
            self.duplicate_builtins
                .push((self.current_module_id, primitive));
            return;
        }
        self.builtin_primitives.push(primitive);
    }

    /// 装配一组垂直能力模块，生成实例级 `AssembledCapabilities`。
    pub fn assemble(
        recipe_id: &'static str,
        policy: &ExecutionPolicy,
        modules: &[&dyn CapabilityModule],
    ) -> Result<AssembledCapabilities, String> {
        let mut assembler = Self::new();
        let mut policy_hooks: Vec<Arc<dyn PolicyHook>> = Vec::new();
        let mut seen_module_ids = BTreeSet::new();

        for module in modules {
            let mod_id = module.id();
            if !seen_module_ids.insert(mod_id) {
                return Err(format!(
                    "recipe `{recipe_id}` mounts duplicate capability module `{mod_id}`"
                ));
            }
            assembler.current_module_id = mod_id;
            {
                let mut ctx = AssemblyContext {
                    recipe_id,
                    policy,
                    assembler: &mut assembler,
                };
                module.register(&mut ctx);
            }
            policy_hooks.extend(module.policy_hooks(policy));
        }

        if let Some((module_id, primitive)) = assembler.duplicate_builtins.first() {
            return Err(format!(
                "recipe `{recipe_id}` has duplicate builtin primitive `{primitive}` registered by module `{module_id}`"
            ));
        }

        // Step 1：先取全量 47 项冻结快照（槽位序 + 权威 winner/exposure）与定义序工具表。
        let full_snapshot = ToolRegistrySnapshot::builtin()?;
        let full_definitions = builtin_tools();

        let full_builtin_primitives: BTreeSet<&str> = full_snapshot
            .descriptors
            .iter()
            .map(|d| d.identity.primitive_name.as_str())
            .collect();
        for &primitive in &assembler.builtin_primitives {
            if !full_builtin_primitives.contains(primitive) {
                return Err(format!(
                    "recipe `{recipe_id}` references unknown builtin primitive `{primitive}`"
                ));
            }
        }

        // 收集内建保留名称集合（47 项 model_name / canonical_name / primitive_name / aliases），
        // 防止 RecipeExtension 占用任何内建名称。
        let mut reserved_builtin_names: BTreeSet<String> = BTreeSet::new();
        for d in &full_snapshot.descriptors {
            reserved_builtin_names.insert(d.identity.model_name.clone());
            reserved_builtin_names.insert(d.identity.canonical_name.clone());
            reserved_builtin_names.insert(d.identity.primitive_name.clone());
            for alias in &d.aliases {
                reserved_builtin_names.insert(alias.clone());
            }
        }

        // Step 2：仅按挂载集合过滤，绝不重算胜者与暴露位。
        let mounted_set: BTreeSet<&str> = assembler.builtin_primitives.iter().copied().collect();
        let mut descriptors: Vec<ToolDescriptor> = full_snapshot
            .descriptors
            .into_iter()
            .filter(|d| mounted_set.contains(d.identity.primitive_name.as_str()))
            .collect();

        // 定义序模型工具面（严格保持 builtin_tools() 顺序，与 TS1 FROZEN_BUILTIN_SURFACE_ORDER 对齐）。
        let mut model_tools: Vec<ToolDefinition> = full_definitions
            .into_iter()
            .filter(|def| mounted_set.contains(def.name))
            .collect();

        let mut active_primitives: BTreeSet<String> = mounted_set
            .iter()
            .map(|s| (*s).to_string())
            .collect();

        // Step 3：校验并按 (source_id, model_name) 确定性追加 RecipeExtension。
        let mut validated_extensions: Vec<(ToolDescriptor, Arc<dyn PrimitiveToolHandler>)> =
            Vec::with_capacity(assembler.extensions.len());
        let mut seen_ext_ids = BTreeSet::new();
        let mut seen_ext_model_names = BTreeSet::new();
        let mut seen_ext_primitive_names = BTreeSet::new();

        for (descriptor, handler) in assembler.extensions {
            if descriptor.identity.source != ToolDescriptorSource::Dynamic {
                return Err(format!(
                    "recipe extension `{}` must declare ToolDescriptorSource::Dynamic",
                    descriptor.identity.descriptor_id
                ));
            }
            if !descriptor.identity.descriptor_id.starts_with("dynamic:") {
                return Err(format!(
                    "recipe extension `{}` must use `dynamic:` descriptor_id prefix",
                    descriptor.identity.descriptor_id
                ));
            }
            if descriptor.handler_provenance.source_id == "builtin-tools" {
                return Err(format!(
                    "recipe extension `{}` cannot claim `builtin-tools` provenance",
                    descriptor.identity.descriptor_id
                ));
            }
            let is_reserved_name = |name: &str| {
                reserved_builtin_names.contains(name)
                    || pony_protocol::tool_contract::contract::is_reserved_builtin_alias(name)
                    || ["workspace_", "workspace.", "time.", "echo.", "web.", "tool."]
                        .iter()
                        .any(|prefix| name.starts_with(prefix))
            };
            if is_reserved_name(&descriptor.identity.model_name)
                || is_reserved_name(&descriptor.identity.canonical_name)
                || is_reserved_name(&descriptor.identity.primitive_name)
            {
                return Err(format!(
                    "recipe extension `{}` collides with a reserved builtin tool name or prefix",
                    descriptor.identity.descriptor_id
                ));
            }
            if !seen_ext_ids.insert(descriptor.identity.descriptor_id.clone()) {
                return Err(format!(
                    "recipe `{recipe_id}` registers duplicate extension descriptor_id `{}`",
                    descriptor.identity.descriptor_id
                ));
            }
            if !seen_ext_model_names.insert(descriptor.identity.model_name.clone()) {
                return Err(format!(
                    "recipe `{recipe_id}` registers duplicate extension model_name `{}`",
                    descriptor.identity.model_name
                ));
            }
            if !seen_ext_primitive_names.insert(descriptor.identity.primitive_name.clone()) {
                return Err(format!(
                    "recipe `{recipe_id}` registers duplicate extension primitive_name `{}`",
                    descriptor.identity.primitive_name
                ));
            }
            validated_extensions.push((descriptor, handler));
        }

        validated_extensions.sort_by(|(a, _), (b, _)| {
            (
                a.handler_provenance.source_id.as_str(),
                a.identity.model_name.as_str(),
                a.identity.descriptor_id.as_str(),
            )
                .cmp(&(
                    b.handler_provenance.source_id.as_str(),
                    b.identity.model_name.as_str(),
                    b.identity.descriptor_id.as_str(),
                ))
        });

        let mut extension_handlers: BTreeMap<String, Arc<dyn PrimitiveToolHandler>> =
            BTreeMap::new();
        for (descriptor, handler) in validated_extensions {
            active_primitives.insert(descriptor.identity.primitive_name.clone());
            model_tools.push(ToolDefinition {
                name: intern_static_str(&descriptor.identity.model_name),
                description: intern_static_str(&descriptor.description),
                input_schema: descriptor.input_schema.clone(),
            });
            extension_handlers.insert(descriptor.identity.descriptor_id.clone(), handler);
            descriptors.push(descriptor);
        }

        let snapshot_id = format!("recipe:{recipe_id}@v1");
        let snapshot = ToolRegistrySnapshot::from_descriptors(snapshot_id, descriptors)?;

        let mounted_modules = seen_module_ids.into_iter().map(str::to_string).collect();
        Ok(AssembledCapabilities {
            recipe_id,
            mounted_modules,
            snapshot,
            model_tools,
            active_primitives,
            composite_primitives: assembler.composite_primitives,
            deferred_primitives: assembler.deferred_primitives,
            extension_handlers,
            policy_hooks,
        })
    }
}

fn intern_static_str(value: &str) -> &'static str {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static INTERN: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let pool = INTERN.get_or_init(|| Mutex::new(HashSet::new()));
    let mut guard = pool.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(&existing) = guard.get(value) {
        return existing;
    }
    let leaked: &'static str = Box::leak(value.to_string().into_boxed_str());
    guard.insert(leaked);
    leaked
}
