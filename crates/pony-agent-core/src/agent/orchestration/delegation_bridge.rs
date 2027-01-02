//! 编排层（`subagent` / `spawn_teammate`）与 `pony_provider::delegation` 的桥接模块。
//!
//! 职责：
//! 1. 解析工具入参中的 `model` / `tier` / `required_capabilities` / `reasoning_effort`；
//! 2. 兼容既有 W2 `(provider_id, model_id)` 显式覆盖语义（配置委派池时严格强制白名单）；
//! 3. 接入 PA-171 `ProviderCooldownRegistry` 执行委派池过滤、能力硬约束校验、全局默认回落与思考强度门控；
//! 4. 为 Lead 会话（`current_subagent_depth() == 0`）渲染紧凑、确定性的委派池上下文段。

use crate::agent::config::{
    ModelCapabilityTag, ModelTier, ProviderReasoningEffort, ProviderRegistryStore,
    ProviderRegistryView, ProviderSelectionResolver, ResolvedProviderSelection,
};
use pony_provider::delegation::{
    build_delegation_pool_entries, is_selection_available_in_cooldown,
    render_delegation_pool_context, resolve_delegation_selection, DelegationDefaultPolicy,
    DelegationTargetRequest,
};
use pony_provider::provider::ProviderCooldownRegistry;

pub(crate) use pony_provider::delegation::DelegationDefaultPolicy as OrchestrationDelegationDefaultPolicy;

#[derive(Debug, Clone, Default)]
pub(crate) struct DelegationArgsOverlay<'a> {
    pub provider_id: Option<&'a str>,
    pub model_id: Option<&'a str>,
    pub model: Option<&'a str>,
    pub tier: Option<&'a str>,
    pub required_capabilities: Option<&'a [String]>,
    pub reasoning_effort: Option<&'a str>,
    pub default_policy: DelegationDefaultPolicy,
}

impl DelegationArgsOverlay<'_> {
    pub(crate) fn has_delegation_directives(&self) -> bool {
        self.model.map(str::trim).is_some_and(|s| !s.is_empty())
            || self.tier.map(str::trim).is_some_and(|s| !s.is_empty())
            || self
                .required_capabilities
                .is_some_and(|caps| caps.iter().any(|s| !s.trim().is_empty()))
            || self
                .reasoning_effort
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
    }

    pub(crate) fn has_legacy_provider_or_model_override(&self) -> bool {
        self.provider_id.map(str::trim).is_some_and(|s| !s.is_empty())
            || self.model_id.map(str::trim).is_some_and(|s| !s.is_empty())
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedDelegationOutcome {
    pub selection: ResolvedProviderSelection,
    pub resolved_model: String,
    pub resolved_tier: Option<String>,
    pub applied_reasoning_effort: Option<String>,
    pub fallback_reason: Option<String>,
}

pub(crate) fn reasoning_effort_as_str(effort: ProviderReasoningEffort) -> &'static str {
    match effort {
        ProviderReasoningEffort::Low => "low",
        ProviderReasoningEffort::Medium => "medium",
        ProviderReasoningEffort::High => "high",
        ProviderReasoningEffort::Max => "max",
    }
}

pub(crate) fn parse_reasoning_effort(raw: &str) -> Result<ProviderReasoningEffort, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Ok(ProviderReasoningEffort::Low),
        "medium" => Ok(ProviderReasoningEffort::Medium),
        "high" => Ok(ProviderReasoningEffort::High),
        "max" => Ok(ProviderReasoningEffort::Max),
        other => Err(format!(
            "invalid_arguments: 无效的 reasoning_effort '{other}'，仅支持 low | medium | high | max"
        )),
    }
}

fn qualify_with_provider(provider: &str, model: &str) -> String {
    let prefix = format!("{provider}/");
    if model.starts_with(&prefix) {
        model.to_string()
    } else {
        format!("{provider}/{model}")
    }
}

fn parse_target_request(
    overlay: &DelegationArgsOverlay<'_>,
) -> Result<DelegationTargetRequest, String> {
    let provider_id = overlay.provider_id.map(str::trim).filter(|s| !s.is_empty());
    let model_id = overlay.model_id.map(str::trim).filter(|s| !s.is_empty());
    let explicit_model = overlay.model.map(str::trim).filter(|s| !s.is_empty());

    let combined_model = match (explicit_model, provider_id, model_id) {
        (Some(m), Some(p), _) | (None, Some(p), Some(m)) => Some(qualify_with_provider(p, m)),
        (Some(m), None, _) | (None, None, Some(m)) => Some(m.to_string()),
        (None, Some(p), None) => {
            return Err(format!(
                "invalid_arguments: 指定 provider_id '{p}' 时请同时提供 model 或 model_id"
            ));
        }
        (None, None, None) => None,
    };

    let tier = match overlay.tier.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(
            ModelTier::parse_str(raw).map_err(|err| format!("invalid_arguments: {err}"))?,
        ),
        None => None,
    };

    let mut required_capabilities = Vec::new();
    if let Some(raw_caps) = overlay.required_capabilities {
        for raw in raw_caps {
            if raw.trim().is_empty() {
                continue;
            }
            let tag = ModelCapabilityTag::parse_str(raw)
                .map_err(|err| format!("invalid_arguments: {err}"))?;
            if !required_capabilities.contains(&tag) {
                required_capabilities.push(tag);
            }
        }
    }

    let reasoning_effort = match overlay
        .reasoning_effort
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(parse_reasoning_effort(raw)?),
        None => None,
    };

    Ok(DelegationTargetRequest {
        model: combined_model,
        tier,
        required_capabilities,
        reasoning_effort,
        default_policy: overlay.default_policy,
    })
}

/// 纯函数委派解析（便于单测注入内存注册表、偏好与冷却注册表）。
pub(crate) fn resolve_orchestration_delegation_with(
    registry: &ProviderRegistryView,
    host_selection: Option<&ResolvedProviderSelection>,
    overlay: &DelegationArgsOverlay<'_>,
    is_selection_available: impl Fn(&ResolvedProviderSelection) -> bool,
    resolve_fn: impl Fn(&str, &str) -> ResolvedProviderSelection,
) -> Result<Option<ResolvedDelegationOutcome>, String> {
    let request = parse_target_request(overlay)?;
    let resolution = resolve_delegation_selection(
        registry,
        host_selection,
        &request,
        is_selection_available,
        resolve_fn,
    )
    .map_err(|err| format!("{}: {}", err.code(), err))?;

    Ok(Some(ResolvedDelegationOutcome {
        resolved_model: resolution.model_id,
        resolved_tier: resolution.tier.map(|t| t.as_str().to_string()),
        applied_reasoning_effort: resolution
            .applied_reasoning_effort
            .map(|e| reasoning_effort_as_str(e).to_string()),
        fallback_reason: resolution.fallback_reason,
        selection: resolution.selection,
    }))
}

/// 判定是否必须走委派池路由：
/// 1. 存在任意新委派参数（`model` / `tier` / `required_capabilities` / `reasoning_effort`）；
/// 2. 或用户已配置非空 `delegation_pool` 且调用方传入了 `provider_id` / `model_id` 覆盖
///    （防止经由旧字段绕过委派池白名单）；
/// 3. 或用户已配置非空 `delegation_pool` 且本次为 fresh 常规派发（`PreferWorkhorsePool`），
///    默认路由至池内 `workhorse` 主力模型而非隐式继承 Lead 旗舰模型。
pub(crate) fn should_use_delegation_router(
    registry: &ProviderRegistryView,
    overlay: &DelegationArgsOverlay<'_>,
) -> bool {
    overlay.has_delegation_directives()
        || (!registry.delegation_pool.is_empty()
            && (overlay.has_legacy_provider_or_model_override()
                || overlay.default_policy == DelegationDefaultPolicy::PreferWorkhorsePool))
}

/// 编排层默认入口（接入 PA-171 全局冷却注册表）。
pub(crate) fn resolve_orchestration_delegation(
    host_selection: Option<&ResolvedProviderSelection>,
    overlay: &DelegationArgsOverlay<'_>,
) -> Result<Option<ResolvedDelegationOutcome>, String> {
    let store = ProviderRegistryStore::new();
    let registry = store.load_view();
    if !should_use_delegation_router(&registry, overlay) {
        let legacy = super::resolve_optional_teammate_provider_selection(
            host_selection,
            overlay.provider_id,
            overlay.model_id,
        )?;
        return Ok(legacy.map(|selection| ResolvedDelegationOutcome {
            resolved_model: selection.model.clone(),
            resolved_tier: None,
            applied_reasoning_effort: selection
                .reasoning_effort
                .map(|e| reasoning_effort_as_str(e).to_string()),
            fallback_reason: None,
            selection,
        }));
    }

    let cooldown = ProviderCooldownRegistry::global();
    resolve_orchestration_delegation_with(
        &registry,
        host_selection,
        overlay,
        |sel| is_selection_available_in_cooldown(cooldown, sel),
        |provider_id, model_id| {
            store.resolve_provider_selection(Some(provider_id), Some(model_id))
        },
    )
}

pub(crate) fn render_lead_delegation_pool_context_with(
    subagent_depth: u32,
    load_registry: impl FnOnce() -> ProviderRegistryView,
) -> Option<String> {
    if subagent_depth > 0 {
        return None;
    }
    let registry = load_registry();
    if registry.delegation_pool.is_empty() {
        return None;
    }
    let entries = build_delegation_pool_entries(&registry);
    render_delegation_pool_context(&entries)
}

/// 仅为宿主 Lead 会话（`current_subagent_depth() == 0`）渲染委派池上下文。
///
/// 当用户未配置委派池时立即返回 `None`（零 token 开销）。
/// 按能力快照判定当前会话是否允许注入 Lead 委派池与子智能体预设摘要。
#[must_use]
pub(crate) fn allows_delegation_pool_context(
    capability_snapshot: Option<&crate::agent::capabilities::TurnCapabilitySnapshot>,
) -> bool {
    let Some(snap) = capability_snapshot else {
        return true;
    };
    if snap.has_immutable_system_prompt() {
        return false;
    }
    if snap.active_primitives.is_empty() && snap.model_tools.is_empty() {
        return !snap.execution_policy.as_deref().is_some_and(|p| {
            p.profile == pony_protocol::execution_policy::PermissionProfile::ReadOnly
        });
    }
    snap.allows_tool_name(pony_protocol::tool_contract::TOOL_SUBAGENT)
        || snap.allows_tool_name(pony_protocol::tool_contract::TOOL_SPAWN_TEAMMATE)
}

pub(crate) fn render_lead_delegation_pool_context() -> Option<String> {
    let depth = crate::agent::subagent_runtime::current_subagent_depth();
    if depth > 0 {
        return None;
    }
    render_lead_delegation_pool_context_with(depth, || ProviderRegistryStore::new().load_view())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::config::{
        ProviderCapabilityPreset, ProviderConfigView, ProviderModelCapabilities,
        ProviderModelConfig, ProviderProtocolEndpoint, ThinkingParamPattern,
    };
    use crate::agent::context::VolatileNotes;
    use crate::agent::turn_prompt_content::TurnPromptContent;
    use pony_protocol::provider_types::{ProviderAuthType, ProviderMessage, ProviderProtocol};
    use pony_provider::provider::{cooldown_key_for, ProviderCooldownEntry};
    use serde_json::json;
    
    fn make_caps(reasoning: bool, video: bool, audio: bool) -> ProviderModelCapabilities {
        ProviderModelCapabilities {
            context_window_tokens: Some(200_000),
            supports_tools: true,
            supports_streaming: true,
            supports_image_input: true,
            supports_reasoning: reasoning,
            supports_video_input: video,
            supports_audio_input: audio,
            supports_image_output: false,
            supports_video_output: false,
            supports_audio_output: false,
            supports_pdf_input: false,
        }
    }

    fn make_provider(id: &str, name: &str, models: Vec<ProviderModelConfig>) -> ProviderConfigView {
        ProviderConfigView {
            id: id.to_string(),
            name: name.to_string(),
            protocol: ProviderProtocol::OpenAiResponses,
            base_url: format!("https://{name}.invalid/v1"),
            auth_type: ProviderAuthType::Bearer,
            api_key_env_var: "KEY".to_string(),
            api_key_value: String::new(),
            api_key_present: true,
            supported_protocols: vec![ProviderProtocol::OpenAiResponses],
            endpoints: vec![ProviderProtocolEndpoint {
                protocol: ProviderProtocol::OpenAiResponses,
                enabled: true,
                base_url: format!("https://{name}.invalid/v1"),
                auth_type: ProviderAuthType::Bearer,
            }],
            selected_model_id: models.first().map(|m| m.id.clone()),
            models,
        }
    }

    fn test_registry() -> ProviderRegistryView {
        ProviderRegistryView {
            preferred_model_ids: vec![],
            delegation_pool: vec![],
            providers: vec![
                make_provider(
                    "p-main",
                    "main",
                    vec![
                        ProviderModelConfig {
                            id: "m-light".to_string(),
                            name: "Fast Light".to_string(),
                            model: "fast-light".to_string(),
                            temperature: 0.2,
                            max_output_tokens: 4096,
                            capability_preset: ProviderCapabilityPreset::Custom,
                            reasoning_effort: None,
                            reasoning_budget_tokens: None,
                            protocol: Some(ProviderProtocol::OpenAiResponses),
                            base_url: None,
                            tier: Some(ModelTier::Workhorse),
                            note: None,
                            alias: None,
                            capabilities: make_caps(false, false, false),
                        },
                        ProviderModelConfig {
                            id: "m-adv".to_string(),
                            name: "GPT 6.3 Astra".to_string(),
                            model: "gpt-6.3-astra".to_string(),
                            temperature: 0.2,
                            max_output_tokens: 16384,
                            capability_preset: ProviderCapabilityPreset::Custom,
                            reasoning_effort: Some(ProviderReasoningEffort::Medium),
                            reasoning_budget_tokens: None,
                            protocol: Some(ProviderProtocol::OpenAiResponses),
                            base_url: None,
                            tier: Some(ModelTier::Flagship),
                            note: None,
                            alias: None,
                            capabilities: make_caps(true, true, true),
                        },
                    ],
                ),
                make_provider(
                    "p-fallback",
                    "fallback",
                    vec![ProviderModelConfig {
                        id: "m-default".to_string(),
                        name: "Global Default".to_string(),
                        model: "global-default".to_string(),
                        temperature: 0.2,
                        max_output_tokens: 8192,
                        capability_preset: ProviderCapabilityPreset::Custom,
                        reasoning_effort: Some(ProviderReasoningEffort::Medium),
                        reasoning_budget_tokens: None,
                        protocol: Some(ProviderProtocol::OpenAiResponses),
                        base_url: None,
                        tier: Some(ModelTier::Workhorse),
                        note: None,
                        alias: None,
                        capabilities: make_caps(true, false, false),
                    }],
                ),
                make_provider(
                    "provider-openai",
                    "openai",
                    vec![ProviderModelConfig {
                        id: "m-oai".to_string(),
                        name: "GPT 4.1 Mini".to_string(),
                        model: "gpt-4.1-mini".to_string(),
                        temperature: 0.2,
                        max_output_tokens: 4096,
                        capability_preset: ProviderCapabilityPreset::Custom,
                        reasoning_effort: None,
                        reasoning_budget_tokens: None,
                        protocol: Some(ProviderProtocol::OpenAiResponses),
                        base_url: None,
                        tier: Some(ModelTier::Workhorse),
                        note: None,
                        alias: None,
                        capabilities: make_caps(false, false, false),
                    }],
                ),
                make_provider(
                    "provider-openrouter",
                    "openrouter",
                    vec![ProviderModelConfig {
                        id: "m-or".to_string(),
                        name: "OpenAI GPT-4.1 Mini".to_string(),
                        model: "openai/gpt-4.1-mini".to_string(),
                        temperature: 0.2,
                        max_output_tokens: 4096,
                        capability_preset: ProviderCapabilityPreset::Custom,
                        reasoning_effort: None,
                        reasoning_budget_tokens: None,
                        protocol: Some(ProviderProtocol::OpenAiResponses),
                        base_url: None,
                        tier: Some(ModelTier::Workhorse),
                        note: None,
                        alias: None,
                        capabilities: make_caps(true, false, false),
                    }],
                ),
            ],
            selected_provider_id: Some("p-main".to_string()),
            upstream_policy: Default::default(),
            failover_provider_ids: Vec::new(),
        }
    }

    fn resolve_from(
        reg: &ProviderRegistryView,
    ) -> impl Fn(&str, &str) -> ResolvedProviderSelection + '_ {
        move |pid, mid| {
            let p = reg.providers.iter().find(|p| p.id == pid).unwrap();
            let m = p.models.iter().find(|m| m.id == mid).unwrap();
            ResolvedProviderSelection {
                requested_name: p.name.clone(),
                provider_name: p.name.clone(),
                protocol: p.protocol.clone(),
                base_url: p.base_url.clone(),
                auth_type: p.auth_type.clone(),
                api_key_env_var: p.api_key_env_var.clone(),
                api_key: Some("k".to_string()),
                model: m.model.clone(),
                temperature: m.temperature,
                max_output_tokens: m.max_output_tokens,
                reasoning_effort: m.reasoning_effort,
                reasoning_budget_tokens: m.reasoning_budget_tokens,
                capabilities: m.capabilities.clone(),
                thinking_param_pattern: ThinkingParamPattern::EffortStandard,
            }
        }
    }

    #[test]
    fn parses_tier_short_capability_aliases_and_reasoning_effort() {
        let mut reg = test_registry();
        reg.delegation_pool = vec!["fast-light".to_string(), "gpt-6.3-astra".to_string()];
        let caps = vec!["vid".to_string(), "aud".to_string()];
        let overlay = DelegationArgsOverlay {
            tier: Some("flagship"),
            required_capabilities: Some(&caps),
            reasoning_effort: Some("high"),
            ..Default::default()
        };
        let out = resolve_orchestration_delegation_with(
            &reg,
            None,
            &overlay,
            |_| true,
            resolve_from(&reg),
        )
        .unwrap()
        .unwrap();
        assert_eq!(out.resolved_model, "gpt-6.3-astra");
        assert_eq!(out.resolved_tier.as_deref(), Some("flagship"));
        assert_eq!(out.applied_reasoning_effort.as_deref(), Some("high"));
        assert_eq!(
            out.selection.reasoning_effort,
            Some(ProviderReasoningEffort::High)
        );
    }

    #[test]
    fn rejects_invalid_tier_or_effort_with_invalid_arguments_prefix() {
        let reg = test_registry();
        let err = resolve_orchestration_delegation_with(
            &reg,
            None,
            &DelegationArgsOverlay {
                tier: Some("frontier"),
                ..Default::default()
            },
            |_| true,
            resolve_from(&reg),
        )
        .unwrap_err();
        assert!(err.starts_with("invalid_arguments:"));

        let err = resolve_orchestration_delegation_with(
            &reg,
            None,
            &DelegationArgsOverlay {
                reasoning_effort: Some("ultra"),
                ..Default::default()
            },
            |_| true,
            resolve_from(&reg),
        )
        .unwrap_err();
        assert!(err.starts_with("invalid_arguments:"));
    }

    #[test]
    fn legacy_provider_model_override_cannot_bypass_configured_delegation_pool() {
        let mut reg = test_registry();
        reg.delegation_pool = vec!["fast-light".to_string()];
        let overlay = DelegationArgsOverlay {
            provider_id: Some("p-main"),
            model_id: Some("gpt-6.3-astra"),
            ..Default::default()
        };
        assert!(should_use_delegation_router(&reg, &overlay));
        let err = resolve_orchestration_delegation_with(
            &reg,
            None,
            &overlay,
            |_| true,
            resolve_from(&reg),
        )
        .unwrap_err();
        assert!(err.starts_with("delegation_model_not_in_pool:"));
    }

    #[test]
    fn provider_id_plus_slash_model_preserves_provider_qualification() {
        let mut reg = test_registry();
        reg.delegation_pool = vec![
            "provider-openai/gpt-4.1-mini".to_string(),
            "provider-openrouter/openai/gpt-4.1-mini".to_string(),
        ];
        let overlay = DelegationArgsOverlay {
            provider_id: Some("openrouter"),
            model: Some("openai/gpt-4.1-mini"),
            ..Default::default()
        };
        let out = resolve_orchestration_delegation_with(
            &reg,
            None,
            &overlay,
            |_| true,
            resolve_from(&reg),
        )
        .unwrap()
        .unwrap();
        assert_eq!(out.selection.provider_name, "openrouter");
        assert_eq!(out.resolved_model, "openai/gpt-4.1-mini");
    }

    #[test]
    fn pa171_cooldown_skips_cooling_model_and_falls_back_to_global_default() {
        let mut reg = test_registry();
        reg.selected_provider_id = Some("p-fallback".to_string());
        reg.delegation_pool = vec!["fast-light".to_string()];
        let cooldown = ProviderCooldownRegistry::new();
        let cooled_sel = resolve_from(&reg)("p-main", "m-light");
        cooldown.enter(
            &cooldown_key_for(&cooled_sel),
            ProviderCooldownEntry { until_unix_ms: u64::MAX / 2, class: "rate_limited", retry_after_s: Some(60) },
        );

        let overlay = DelegationArgsOverlay {
            tier: Some("workhorse"),
            ..Default::default()
        };
        let out = resolve_orchestration_delegation_with(
            &reg,
            None,
            &overlay,
            |sel| is_selection_available_in_cooldown(&cooldown, sel),
            resolve_from(&reg),
        )
        .unwrap()
        .unwrap();
        assert_eq!(out.resolved_model, "global-default");
        assert_eq!(
            out.fallback_reason.as_deref(),
            Some("tier_unavailable:workhorse->global_default")
        );
    }

    #[test]
    fn lead_context_skips_subagent_depth_and_empty_pool_and_populates_both_views() {
        let mut reg = test_registry();
        reg.delegation_pool = vec!["fast-light".to_string()];
        // 子智能体深度 > 0 绝不注入且不触发注册表读取
        let sub_ctx = render_lead_delegation_pool_context_with(1, || {
            panic!("subagent depth must not load registry")
        });
        assert!(sub_ctx.is_none());

        // 空池不注入
        let empty_reg = test_registry();
        let empty_ctx = render_lead_delegation_pool_context_with(0, || empty_reg);
        assert!(empty_ctx.is_none());

        // Lead 深度 0 + 非空池同时覆盖 normalized 与 native 双视图
        let lead_ctx = render_lead_delegation_pool_context_with(0, || reg.clone())
            .expect("lead context should render");
        let content = TurnPromptContent {
            base: vec!["base".to_string()],
            domain_profile: vec![],
            semistable: vec!["workspace".to_string()],
            memory: vec![],
            volatile: VolatileNotes::default(),
        }
        .with_delegation_pool(Some(lead_ctx.clone()));

        let norm = content.normalized_prefix(None, ProviderMessage::user("hi"));
        assert!(norm.iter().any(|m| m.content.contains("[Smart Route Pool]")));
        let native = content.native_prefix(None, json!({"role": "user", "content": "hi"}));
        assert!(native
            .iter()
            .any(|m| m["content"].as_str().unwrap_or("").contains("[Smart Route Pool]")));
    }

    #[test]
    fn allows_delegation_pool_context_gates_by_delegation_capability() {
        use crate::agent::capabilities::TurnCapabilitySnapshot;
        use pony_protocol::execution_policy::{ExecutionPolicy, PermissionProfile};
        use std::collections::BTreeSet;
        use std::sync::Arc;

        fn snap(
            primitives: &[&str],
            policy: Option<ExecutionPolicy>,
            immutable: bool,
        ) -> TurnCapabilitySnapshot {
            TurnCapabilitySnapshot {
                model_tools: Vec::new(),
                active_primitives: primitives.iter().map(|s| (*s).to_string()).collect::<BTreeSet<_>>(),
                tool_surface_is_dynamic: false,
                rendered_base_prompt: Arc::from(""),
                rendered_team_policy: None,
                rendered_preset_persona: None,
                immutable_system_prompt: immutable.then(|| Arc::from("pinned")),
                execution_policy: policy.map(Arc::new),
            }
        }

        assert!(allows_delegation_pool_context(None));

        let immutable = snap(&["subagent"], None, true);
        assert!(!allows_delegation_pool_context(Some(&immutable)));

        let ro_policy = ExecutionPolicy::non_interactive(PermissionProfile::ReadOnly);
        let empty_ro = snap(&[], Some(ro_policy.clone()), false);
        assert!(!allows_delegation_pool_context(Some(&empty_ro)));

        let ro_no_delegation = snap(&["read_file", "grep"], Some(ro_policy.clone()), false);
        assert!(!allows_delegation_pool_context(Some(&ro_no_delegation)));

        let headless_ro_with_subagent = snap(&["read_file", "subagent"], Some(ro_policy), false);
        assert!(allows_delegation_pool_context(Some(&headless_ro_with_subagent)));

        let with_teammate = snap(&["spawn_teammate"], None, false);
        assert!(allows_delegation_pool_context(Some(&with_teammate)));
    }

}
