//! Wave 3：轮初冻结的实例级能力视图（`TurnCapabilitySnapshot`）。
//!
//! 命名刻意与 `pony_protocol::tool_contract::TurnToolView` 区分（不碰撞既有协议类型）。
//! 在 `prepare_turn` 轮初一次性冻结并同时透传给主对话 `build_request_with_capability_snapshot`
//! 与 Prefix-Fork `CompactionPrefixContext`，确保：
//! 1. 模型可见 `ToolDefinition` 列表与实例级 `ToolRegistrySnapshot` 彻底统一（零中间态）；
//! 2. 主对话与 Prefix-Fork 压缩的 `stable_input_prefix` 与工具列表逐字节一致（保 KV Cache）；
//! 3. `ToolSearch`、`list_skills_for_planner`、`LocalTurnPlanner` 与技能目录共享同一 `active_primitives` 真源。

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::agent::tools::ToolDefinition;

/// 轮初冻结的不可变实例级能力快照。
#[derive(Clone)]
pub struct TurnCapabilitySnapshot {
    /// 模型可见工具定义列表（严格保持定义序，已叠加经 `McpOverlayModule` 过滤后的外部工具）。
    pub model_tools: Vec<ToolDefinition>,
    /// 本轮生效的活跃 primitive 集合（含内建与 RecipeExtension，已与策略/视觉/极简模式求交）。
    pub active_primitives: BTreeSet<String>,
    /// 工具面是否含跨轮可变来源（仅观测用途，用于 KV Cache 归因）。
    pub tool_surface_is_dynamic: bool,
    /// 轮初冻结的实例级基座系统提示词。
    pub rendered_base_prompt: Arc<str>,
    /// 轮初冻结的实例级编排策略段（`FullTeamOrchestration` 或 `ReadOnlySubagent`，否则 `None`）。
    pub rendered_team_policy: Option<Arc<str>>,
    /// 轮初冻结的预设子智能体追加角色块（仅预设子会话存在）。
    pub rendered_preset_persona: Option<Arc<str>>,
    /// 宿主显式固定的不可变系统提示词（存在时在 Standard 与 Minimal 模式下均优先于内置模板，并跳过默认 domain profile 注入）。
    pub immutable_system_prompt: Option<Arc<str>>,
    /// 轮初冻结的执行策略（供技能目录后置过滤，不污染全局 hotloader）。
    pub execution_policy: Option<Arc<pony_protocol::execution_policy::ExecutionPolicy>>,
}

impl std::fmt::Debug for TurnCapabilitySnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnCapabilitySnapshot")
            .field(
                "model_tool_names",
                &self.model_tools.iter().map(|t| t.name).collect::<Vec<_>>(),
            )
            .field("active_primitives", &self.active_primitives)
            .field("tool_surface_is_dynamic", &self.tool_surface_is_dynamic)
            .field("rendered_base_prompt_len", &self.rendered_base_prompt.len())
            .field("has_team_policy", &self.rendered_team_policy.is_some())
            .field("has_preset_persona", &self.rendered_preset_persona.is_some())
            .field("has_immutable_system_prompt", &self.has_immutable_system_prompt())
            .field("has_execution_policy", &self.execution_policy.is_some())
            .finish_non_exhaustive()
    }
}

impl TurnCapabilitySnapshot {
    /// 是否由宿主通过 `immutable_system_prompt` 锁定系统提示词。
    #[must_use]
    pub fn has_immutable_system_prompt(&self) -> bool {
        self.immutable_system_prompt.is_some()
    }

    /// 判断指定工具名（model_name 或 canonical/primitive 名）是否处于本轮活跃集合内。
    #[must_use]
    pub fn allows_tool_name(&self, tool_name: &str) -> bool {
        if self.active_primitives.contains(tool_name) {
            return true;
        }
        if let Some(canon) = crate::agent::tools::canonical_tool_name(tool_name) {
            if self.active_primitives.contains(canon) {
                return true;
            }
        }
        let target_canon = crate::agent::tools::canonical_tool_name(tool_name).unwrap_or(tool_name);
        self.model_tools.iter().any(|def| {
            def.name == tool_name
                || crate::agent::tools::canonical_tool_name(def.name) == Some(target_canon)
        })
    }
}
