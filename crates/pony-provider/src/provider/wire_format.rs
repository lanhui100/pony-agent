use super::{
    normalize_token_usage, openai_safe_tool_name, provider_log,
    USAGE_ORIGIN_PROVIDER,
};
use crate::config::{ProviderReasoningEffort, ResolvedProviderSelection, ThinkingParamPattern};
use crate::tool_pruner::PruneBudget;
use std::collections::{BTreeSet, HashMap, VecDeque};
use pony_protocol::input::TurnInputImage;
use pony_protocol::provider_types::{
    ProviderAuthType, ProviderMessage, ProviderProtocol, ProviderRequest, ProviderRole,
    TokenUsage,
};
use pony_protocol::tool_contract::{builtin_tool_surface, ToolCall, ToolDefinition, ToolResult};
use serde_json::{json, Value};

pub(super) fn with_openai_request_options(mut body: Value, config: &ResolvedProviderSelection) -> Value {
    // 输出上限哨兵 0 = 不向上游声明上限，由网关/模型自行决定（省略字段，而非传 0/4096）。
    if body.get("max_tokens").and_then(Value::as_u64) == Some(0) {
        if let Some(obj) = body.as_object_mut() {
            obj.remove("max_tokens");
        }
    }
    provider_log(format!(
        "with_openai_request_options pattern={:?} supports_reasoning={} reasoning_effort={:?}",
        config.thinking_param_pattern,
        config.capabilities.supports_reasoning,
        config.reasoning_effort,
    ));

    if thinking_param_needs_thinking_toggle(config) {
        body["thinking"] = json!({
            "type": "enabled"
        });
    }

    match config.thinking_param_pattern {
        ThinkingParamPattern::EffortWithNone => {
            let effort = config
                .reasoning_effort
                .as_ref()
                .map_or("medium", deepseek_reasoning_effort_label);
            body["reasoning_effort"] = Value::String(effort.to_string());
        }
        ThinkingParamPattern::EffortStandard => {
            if let Some(effort) = config.reasoning_effort.as_ref() {
                body["reasoning_effort"] =
                    Value::String(reasoning_effort_label(effort).to_string());
            }
        }
        ThinkingParamPattern::AnthropicThinking => {
            if let Some(budget) = config.reasoning_budget_tokens.filter(|b| *b > 0) {
                body["thinking"] = json!({
                    "type": "enabled",
                    "budget_tokens": budget
                });
            }
        }
        ThinkingParamPattern::None | ThinkingParamPattern::ThinkingToggle => {}
    }

    if config.capabilities.supports_reasoning {
        if let Some(obj) = body.as_object_mut() {
            obj.remove("temperature");
        }
    }

    body
}

/// 判断当前 `OpenAiCompletions` 配置是否支持顶层 `prompt_cache_key` 字段。
///
/// 仅对已知支持或兼容该字段的供应商/网关放行（OpenAI / DeepSeek / WorkBuddy / OpenRouter /
/// LiteLLM / PonyLLM / Azure OpenAI），避免严格校验未知字段的第三方 OpenAI 兼容网关返回 HTTP 400。
fn extract_url_host(url: &str) -> &str {
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = after_scheme.split('/').next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    host_port.split(':').next().unwrap_or("")
}

pub(super) fn supports_openai_completions_prompt_cache_key(
    config: &ResolvedProviderSelection,
) -> bool {
    if config.protocol == ProviderProtocol::OpenAiResponses {
        return true;
    }
    let provider = config.provider_name.to_ascii_lowercase();
    let requested = config.requested_name.to_ascii_lowercase();
    let host = extract_url_host(&config.base_url).to_ascii_lowercase();
    let known_domains = [
        "api.openai.com",
        "openai.azure.com",
        "api.deepseek.com",
        "openrouter.ai",
        "ponyjob.top",
        "workbuddy.cn",
        "workbuddy.ai",
    ];
    if !host.is_empty()
        && known_domains.iter().any(|domain| {
            host == *domain
                || host
                    .strip_suffix(domain)
                    .is_some_and(|prefix| prefix.ends_with('.'))
        })
    {
        return true;
    }
    let known_providers = [
        "openai",
        "deepseek",
        "workbuddy",
        "openrouter",
        "litellm",
        "ponyllm",
        "ponyjob",
        "azure",
    ];
    known_providers
        .iter()
        .any(|needle| provider.contains(needle) || requested.contains(needle))
}

pub(super) fn attach_prompt_cache_key(mut body: Value, prompt_cache_key: Option<&str>) -> Value {
    if let Some(key) = prompt_cache_key.map(str::trim).filter(|k| !k.is_empty()) {
        body["prompt_cache_key"] = Value::String(key.to_string());
    }
    body
}

pub(super) fn with_openai_request_options_for_request(
    body: Value,
    config: &ResolvedProviderSelection,
    prompt_cache_key: Option<&str>,
) -> Value {
    let body = with_openai_request_options(body, config);
    if supports_openai_completions_prompt_cache_key(config) {
        attach_prompt_cache_key(body, prompt_cache_key)
    } else {
        body
    }
}

struct AffinityIdentity {
    host: String,
    provider: String,
    requested: String,
    model: String,
}

impl AffinityIdentity {
    fn from_config(config: &ResolvedProviderSelection) -> Self {
        Self {
            host: extract_url_host(&config.base_url).to_ascii_lowercase(),
            provider: config.provider_name.to_ascii_lowercase(),
            requested: config.requested_name.to_ascii_lowercase(),
            model: config.model.to_ascii_lowercase(),
        }
    }

    fn is_local_host(&self) -> bool {
        matches!(self.host.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]")
    }

    fn is_deepseek_family(&self) -> bool {
        const NEEDLES: [&str; 4] = ["deepseek", "ponyllm", "ponyjob", "workbuddy"];
        NEEDLES.iter().any(|needle| {
            self.host.contains(needle)
                || self.provider.contains(needle)
                || self.requested.contains(needle)
                || self.model.contains(needle)
        })
    }
}

/// 判断当前 provider/网关是否支持 HTTP Header 级会话亲和路由键（对齐 DSH `x-deepseek-harness-session-id`）。
pub(super) fn supports_prompt_cache_affinity_headers(
    config: &ResolvedProviderSelection,
) -> bool {
    if supports_openai_completions_prompt_cache_key(config) {
        return true;
    }
    let id = AffinityIdentity::from_config(config);
    if id.is_local_host() && id.is_deepseek_family() {
        return true;
    }
    if config.protocol == ProviderProtocol::AnthropicMessages {
        const KNOWN: [&str; 7] = [
            "anthropic.com",
            "ponyjob.top",
            "ponyllm",
            "workbuddy",
            "deepseek",
            "openrouter",
            "litellm",
        ];
        return KNOWN.iter().any(|needle| {
            id.host.contains(needle)
                || id.provider.contains(needle)
                || id.requested.contains(needle)
        });
    }
    false
}

/// 为当前请求计算应附加的 HTTP 粘性路由头列表；严格未知第三方网关、空键或非法 Header 字符返回空列表。
pub(super) fn prompt_cache_affinity_headers(
    config: &ResolvedProviderSelection,
    prompt_cache_key: Option<&str>,
) -> Vec<(&'static str, String)> {
    let Some(key) = prompt_cache_key.map(str::trim).filter(|k| !k.is_empty()) else {
        return Vec::new();
    };
    if reqwest::header::HeaderValue::from_str(key).is_err() {
        return Vec::new();
    }
    if !supports_prompt_cache_affinity_headers(config) {
        return Vec::new();
    }
    let mut headers = vec![
        ("x-session-id", key.to_string()),
        ("x-prompt-cache-key", key.to_string()),
    ];
    let id = AffinityIdentity::from_config(config);
    if id.is_deepseek_family() {
        headers.push(("x-deepseek-harness-session-id", key.to_string()));
    }
    headers
}

/// 将会话亲和 HTTP Header 附加到 `reqwest::RequestBuilder`（无键、非法字符或非白名单网关原样透传）。
pub(super) fn attach_prompt_cache_headers(
    mut request: reqwest::RequestBuilder,
    config: &ResolvedProviderSelection,
    prompt_cache_key: Option<&str>,
) -> reqwest::RequestBuilder {
    for (name, value) in prompt_cache_affinity_headers(config, prompt_cache_key) {
        request = request.header(name, value);
    }
    request
}

/// Resolves the effective auth type for anthropic-protocol requests.
///
/// `Auto` derives from the protocol: anthropic → x-api-key, openai → bearer.
/// This allows providers like SenseNova that expose an Anthropic-compatible
/// endpoint but require `Authorization: Bearer` instead of `x-api-key`.
pub(super) fn resolve_anthropic_auth_type(config: &ResolvedProviderSelection) -> ProviderAuthType {
    match &config.auth_type {
        ProviderAuthType::Auto => {
            if config.protocol.is_anthropic() {
                ProviderAuthType::XApiKey
            } else {
                ProviderAuthType::Bearer
            }
        }
        ProviderAuthType::Bearer => ProviderAuthType::Bearer,
        ProviderAuthType::XApiKey => ProviderAuthType::XApiKey,
    }
}

/// 在 Anthropic 请求的 `messages` 尾部放置单个 `ephemeral` cache_control 断点：
/// 先清除历史块中可能残留的旧断点（避免超过 Anthropic 4 断点上限），再为最后一条可缓存消息块加标记
/// （跳过 `thinking` / `redacted_thinking` 及空文本块）。与 system(最多 2: System + Developer) + tools(1) 合计最多 4 断点（严守 Anthropic 4 断点上限）。
pub(super) fn attach_anthropic_messages_cache_breakpoint(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for msg in messages.iter_mut() {
        if let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) {
            for block in blocks.iter_mut() {
                if let Some(obj) = block.as_object_mut() {
                    obj.remove("cache_control");
                }
            }
        }
    }
    let bp = json!({ "type": "ephemeral" });
    for msg in messages.iter_mut().rev() {
        match msg.get_mut("content") {
            Some(Value::String(text)) if !text.is_empty() => {
                let owned = std::mem::take(text);
                msg["content"] = json!([{
                    "type": "text",
                    "text": owned,
                    "cache_control": bp,
                }]);
                return;
            }
            Some(Value::Array(blocks)) => {
                for block in blocks.iter_mut().rev() {
                    let Some(obj) = block.as_object_mut() else {
                        continue;
                    };
                    let block_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
                    if matches!(block_type, "thinking" | "redacted_thinking") {
                        continue;
                    }
                    if block_type == "text"
                        && obj.get("text").and_then(Value::as_str).unwrap_or("").is_empty()
                    {
                        continue;
                    }
                    obj.insert("cache_control".to_string(), bp);
                    return;
                }
            }
            _ => {}
        }
    }
}

pub(super) fn with_anthropic_request_options(mut body: Value, config: &ResolvedProviderSelection) -> Value {
    // Anthropic Messages 协议强制要求 max_tokens 字段（不可省略）；哨兵 0 时取安全兜底。
    const ANTHROPIC_REQUIRED_MAX_TOKENS_FALLBACK: u32 = 128_000;
    if body.get("max_tokens").and_then(Value::as_u64) == Some(0) {
        if let Some(obj) = body.as_object_mut() {
            obj.insert(
                "max_tokens".to_string(),
                json!(ANTHROPIC_REQUIRED_MAX_TOKENS_FALLBACK),
            );
        }
    }
    if config.capabilities.supports_reasoning {
        if let Some(budget_tokens) = config.reasoning_budget_tokens.filter(|budget| *budget > 0) {
            body["thinking"] = json!({
                "type": "enabled",
                "budget_tokens": budget_tokens
            });
            // Anthropic extended thinking forbids explicit temperature and requires max_tokens > budget_tokens.
            if let Some(obj) = body.as_object_mut() {
                obj.remove("temperature");
                let current_max = obj.get("max_tokens").and_then(Value::as_u64).unwrap_or(0);
                let budget_u64 = u64::from(budget_tokens);
                if current_max <= budget_u64 {
                    obj.insert(
                        "max_tokens".to_string(),
                        json!(budget_u64.saturating_add(1024)),
                    );
                }
            }
        }
    }
    attach_anthropic_messages_cache_breakpoint(&mut body);

    body
}

pub(super) fn apply_openai_tool_capability(
    mut body: Value,
    tools: &[ToolDefinition],
    config: &ResolvedProviderSelection,
) -> Value {
    let has_serialized_tools = body
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|entries| !entries.is_empty());
    let supports_tools =
        config.capabilities.supports_tools && !tools.is_empty() && has_serialized_tools;
    let supports_tool_choice = thinking_param_supports_tool_choice(config);

    if supports_tools {
        if !supports_tool_choice {
            if let Some(object) = body.as_object_mut() {
                object.remove("tool_choice");
            }
        }
        return body;
    }

    if let Some(object) = body.as_object_mut() {
        object.remove("tools");
        object.remove("tool_choice");
    }
    body
}

pub(super) fn apply_anthropic_tool_capability(
    mut body: Value,
    tools: &[ToolDefinition],
    config: &ResolvedProviderSelection,
) -> Value {
    let has_serialized_tools = body
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|entries| !entries.is_empty());
    if config.capabilities.supports_tools && !tools.is_empty() && has_serialized_tools {
        return body;
    }

    if let Some(object) = body.as_object_mut() {
        object.remove("tools");
        object.remove("tool_choice");
    }
    body
}

pub(super) fn thinking_param_needs_thinking_toggle(config: &ResolvedProviderSelection) -> bool {
    config.thinking_param_pattern == ThinkingParamPattern::ThinkingToggle
}

pub(super) fn thinking_param_supports_tool_choice(config: &ResolvedProviderSelection) -> bool {
    config.thinking_param_pattern != ThinkingParamPattern::ThinkingToggle
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "shared with Option::map and responses_api")]
pub(super) fn reasoning_effort_label(effort: &ProviderReasoningEffort) -> &'static str {
    match effort {
        ProviderReasoningEffort::Low => "low",
        ProviderReasoningEffort::Medium => "medium",
        ProviderReasoningEffort::High => "high",
        ProviderReasoningEffort::Max => "max",
    }

}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "shared with Option::map")]
pub(super) fn deepseek_reasoning_effort_label(effort: &ProviderReasoningEffort) -> &'static str {
    match effort {
        ProviderReasoningEffort::Low => "low",
        ProviderReasoningEffort::Medium => "medium",
        ProviderReasoningEffort::High | ProviderReasoningEffort::Max => "high",
    }
}

pub(super) fn to_chat_role(role: &ProviderRole) -> &'static str {
    match role {
        ProviderRole::System | ProviderRole::Developer => "system",
        ProviderRole::User => "user",
    }
}

/// 工具数组 → provider 契约视图（**唯一**构建入口，5 处 payload 共用）。
///
/// ADR 0065 decision 4 / ADR 0066（T2 交界修复）：此前是二选一分支 ——
/// `is_builtin_tool_definition_set(tools)` 为真走 registry 投影，为假整组掉进逐条 fallback。
/// 一旦外部 descriptor（MCP / 插件 / 动态工具）进入数组，判定为假 ⇒ 45 个内建工具同时丢掉
/// registry 投影的去重与顺序（`Run`/`Read` 等产品名重复出现），模型工具面前缀被破坏。
///
/// 现在的规则是**分层合并**，而不是二选一：
/// 1. 名字被内建快照承认的条目 ⇒ 整体替换为 registry 投影（去重、registry 序）。
///    纯内建数组的输出与旧「is_builtin_tool_definition_set == true」分支**逐字节相同**。
/// 2. 快照不认识的条目（`mcp__*` / `plugin__*` / 动态名）⇒ 按数组顺序追加在投影之后，
///    逐条走 legacy `contract_view()`（名字原样透传，绝不伪造内建产品名）。
/// 3. 两者都没有（旧 fallback 场景：调用方给了全是未知名字且无内建条目的数组）⇒ 保持旧行为。
///
/// 工具数组 → provider 契约视图（**唯一**构建入口，5 处 payload 共用）。
///
/// **可见性说明**：`pub` 仅为满足契约验收（KV-cache 前缀不变量：追加外部工具后内建 38 项
/// 视图逐字节不变、顺序不变）——它**不是**对外公共 API 承诺，crate 外消费者不要依赖；
/// 语义演进以 `docs/decisions/proposed/0065-tool-surface-single-truth.md` 为准。
pub fn surface_contract_views(
    tools: &[ToolDefinition],
) -> Vec<pony_protocol::tool_contract::ToolDefinitionContractView> {
    if tools.is_empty() {
        return Vec::new();
    }

    let Ok(registry) = pony_protocol::tool_contract::ToolRegistrySnapshot::builtin() else {
        // 内建快照本身不可用属于装配期错误：退回旧 fallback，绝不 panic。
        return legacy_fallback_contract_views(tools);
    };

    let mut owned_primitives: Vec<&str> = Vec::new();
    let mut external_views = Vec::new();
    for tool in tools {
        match registry.resolve(tool.name) {
            Some(descriptor) => owned_primitives.push(descriptor.identity.primitive_name.as_str()),
            None => {
                if !tool.name.trim().is_empty() && !is_internal_builtin_tool_name(tool.name) {
                    // 外部/动态工具：按数组顺序追加，身份仍是调用方给的名字
                    // （绝不映射成内建产品名）。
                    external_views.push(tool.contract_view());
                }
            }
        }
    }

    if owned_primitives.is_empty() {
        // 全是外部/动态名 ⇒ 旧 fallback 语义（含 internal 过滤），不虚构内建面。
        return legacy_fallback_contract_views(tools);
    }

    // 数组是否覆盖了完整的模型可见内建面：
    // - 完整覆盖 ⇒ 直接用全量 registry 投影（去重 + registry 序）。
    // - 子集调用方（例如 subagent 按 tool_surface_policy 裁剪，或仅传部分内建工具）⇒
    //   仅保留调用方实际传入的 builtin primitive 对应的 registry 投影，保持去重、
    //   exposure 过滤与 registry 稳定序；既不静默扩张成完整工具面，也不退化为
    //   legacy_fallback_contract_views（后者会重复发出 Run/Ask/List/Read 等产品名
    //   并泄漏 Deferred 工具，导致上游网关报 400 invalid or duplicated tool name）。
    let builtin_views = builtin_provider_contract_views();
    let full_builtin_surface = builtin_views
        .iter()
        .all(|view| owned_primitives.contains(&view.execution_primitive.as_str()));

    let mut views = if full_builtin_surface {
        builtin_views
    } else {
        builtin_views
            .into_iter()
            .filter(|view| owned_primitives.contains(&view.execution_primitive.as_str()))
            .collect()
    };
    // 外部/MCP 工具按名称字典序稳定排序，防止并发注册顺序漂移击穿 Prompt Cache 前缀。
    external_views.sort_by(|a, b| a.name.cmp(&b.name));
    let mut seen_names: std::collections::HashSet<String> =
        views.iter().map(|view| view.name.clone()).collect();
    for view in external_views {
        if seen_names.insert(view.name.clone()) {
            views.push(view);
        }
    }
    views
}

/// 旧 fallback：逐条 legacy `contract_view()`，挡掉已知 internal / 空工具名并按名字去重。
pub(super) fn legacy_fallback_contract_views(
    tools: &[ToolDefinition],
) -> Vec<pony_protocol::tool_contract::ToolDefinitionContractView> {
    let mut seen_names = std::collections::HashSet::new();
    let mut views: Vec<_> = tools
        .iter()
        .filter(|tool| !tool.name.trim().is_empty() && !is_internal_builtin_tool_name(tool.name))
        .map(ToolDefinition::contract_view)
        .filter(|view| !view.name.trim().is_empty() && seen_names.insert(view.name.clone()))
        .collect();
    views.sort_by(|a, b| a.name.cmp(&b.name));
    views
}

pub(super) fn openai_tools_payload(tools: &[ToolDefinition]) -> Vec<Value> {
    let contract_views = surface_contract_views(tools);
    let mut seen_names = std::collections::HashSet::new();

    contract_views
        .iter()
        .filter_map(|tool| {
            let safe_name = openai_safe_tool_name(&tool.name);
            if safe_name.trim().is_empty() || !seen_names.insert(safe_name.clone()) {
                return None;
            }
            Some(json!({
                "type": "function",
                "function": {
                    "name": safe_name,
                    "description": tool.description,
                    "parameters": tool.input_schema.clone()
                }
            }))
        })
        .collect()
}

pub(super) fn anthropic_tools_payload(tools: &[ToolDefinition]) -> Vec<Value> {
    let contract_views = surface_contract_views(tools);

    let mut payload: Vec<Value> = contract_views
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.input_schema.clone()
            })
        })
        .collect();
    // 在工具列表末尾放置 ephemeral cache_control 断点，启用 Anthropic Tools 级 Prompt Caching。
    if let Some(last) = payload.last_mut().and_then(Value::as_object_mut) {
        last.insert("cache_control".to_string(), json!({ "type": "ephemeral" }));
    }
    payload
}

pub(super) fn provider_tool_contract_views(
    tools: &[ToolDefinition],
) -> Vec<pony_protocol::tool_contract::ToolDefinitionContractView> {
    surface_contract_views(tools)
}

pub(super) fn builtin_provider_contract_views() -> Vec<pony_protocol::tool_contract::ToolDefinitionContractView> {
    builtin_tool_surface()
        .provider_contract_views()
        .expect("default turn tool view must match its registry snapshot")
}

/// W28 附带必修：非 builtin 工具集走 fallback 分支时，仍必须挡住「已知 builtin 但
/// `exposure=Internal`」的名字——否则内部工具（如 `subagent` 桩）可经动态工具通道回流到
/// 模型可见面，绕过 exposure 策略。未知/动态工具（`mcp__<server>__<tool>` 等）原样透传。
pub fn is_internal_builtin_tool_name(name: &str) -> bool {
    use pony_protocol::tool_contract::{canonical_tool_name, tool_exposure_for_name, ToolExposure};
    canonical_tool_name(name).is_some()
        && matches!(tool_exposure_for_name(name), ToolExposure::Internal)
}

/// 工具集合身份判定（ADR 0065 decision 4）：**按 registry 快照事实**判断调用方交来的数组是不是
/// 内建工具面，不再按数组长度 + 逐字节内容比对。
///
/// 旧判据的坑（T1/T2 共有地雷）：一旦外部 descriptor（MCP / 插件）进入数组，长度或内容比对
/// 立刻失配 ⇒ 静默翻转到 fallback，45 个内建工具同时丢掉 descriptor 事实与 registry 排序，
/// 而排序是 KV-cache 稳定前缀的一部分 ⇒ 前缀抖动。
///
/// 新判据：
/// 1. 数组非空，且每个条目的名字都被内建快照按名字承认（任一 exposure）——名字是快照事实，
///    描述/schema 由快照提供，所以数组里手写的描述内容不参与身份判定；
/// 2. 数组覆盖快照投影的全部模型可见 primitive——子集调用方（planner 只给几个工具）仍走
///    fallback，不会被静默扩张成完整工具面。
#[cfg_attr(not(test), expect(dead_code, reason = "used in tests"))]
pub(super) fn is_builtin_tool_definition_set(tools: &[ToolDefinition]) -> bool {
    use pony_protocol::tool_contract::{canonical_tool_name, ToolSurface};

    if tools.is_empty() {
        return false;
    }
    let Ok(surface) = ToolSurface::builtin() else {
        return false;
    };
    if !tools
        .iter()
        .all(|tool| surface.registry.resolve(tool.name).is_some())
    {
        return false;
    }
    let Ok(views) = surface.provider_contract_views() else {
        return false;
    };
    views.iter().all(|view| {
        tools.iter().any(|tool| {
            canonical_tool_name(tool.name) == Some(view.execution_primitive.as_str())
        })
    })
}

pub(super) fn first_openai_message(payload: &Value) -> Result<&Value, String> {
    payload
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .ok_or_else(|| "openai 返回中缺少 message".to_string())
}

pub(super) fn normalize_openai_assistant_message(message: &Value) -> Value {
    let tool_calls = message.get("tool_calls").cloned();
    let has_tool_calls = tool_calls
        .as_ref()
        .and_then(Value::as_array)
        .is_some_and(|calls| !calls.is_empty());
    let content_value = match message.get("content") {
        Some(Value::String(text)) => Value::String(text.clone()),
        Some(Value::Array(items)) => Value::Array(items.clone()),
        Some(Value::Null) | None => {
            if has_tool_calls {
                Value::String(extract_openai_message_text(message).unwrap_or_default())
            } else {
                Value::Null
            }
        }
        Some(other) => other.clone(),
    };

    let reasoning_value = extract_openai_message_reasoning_value(message);
    let reasoning_missing = match reasoning_value.as_ref() {
        Some(Value::Null) | None => true,
        Some(Value::String(text)) => text.trim().is_empty(),
        Some(_) => false,
    };

    let mut normalized = json!({
        "role": "assistant",
        "content": content_value,
    });

    if let Some(tool_calls) = tool_calls {
        normalized["tool_calls"] = tool_calls;
    }

    // DeepSeek thinking 模式：带 tool_calls 的 assistant 消息必须回传非空
    // reasoning_content，否则 API 返回 400（实测校验只要求非空，不校验内容一致性）。
    // 无 tool_calls 且缺失/为空时省略该键，避免向严格 OpenAI 兼容上游发出 `"reasoning_content": null`。
    if !reasoning_missing {
        if let Some(reasoning) = reasoning_value {
            normalized["reasoning_content"] = reasoning;
        }
    } else if has_tool_calls {
        normalized["reasoning_content"] =
            Value::String(TOOL_CALL_REASONING_PLACEHOLDER.to_string());
    }

    normalized
}

pub(super) fn normalize_openai_messages(messages: Vec<Value>) -> Vec<Value> {
    let mut seen_call_ids = BTreeSet::new();
    let mut pending_renames: HashMap<String, VecDeque<String>> = HashMap::new();
    messages
        .into_iter()
        .map(|message| {
            let role = message
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if role == "assistant" {
                let mut normalized = normalize_openai_assistant_message(&message);
                if let Some(calls) = normalized
                    .get_mut("tool_calls")
                    .and_then(Value::as_array_mut)
                {
                    for call in calls.iter_mut() {
                        let Some(original_id) = call
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                        else {
                            continue;
                        };
                        if seen_call_ids.insert(original_id.clone()) {
                            continue;
                        }
                        // 历史里同一 tool_call id 出现第二次：严格 OpenAI 兼容上游（如
                        // gemini-app2api）会以 400 INVALID_TOOL_CALL 拒绝整轮请求。重写重复
                        // 调用的 id，并登记队列让其后的 tool 结果同步改 key。
                        let renamed = unique_tool_call_id(&original_id, &seen_call_ids);
                        call["id"] = Value::String(renamed.clone());
                        seen_call_ids.insert(renamed.clone());
                        pending_renames
                            .entry(original_id)
                            .or_default()
                            .push_back(renamed);
                    }
                }
                normalized
            } else if role == "tool" {
                let mut message = message;
                if let Some(original_id) = message
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                {
                    if let Some(renamed) = pending_renames
                        .get_mut(&original_id)
                        .and_then(VecDeque::pop_front)
                    {
                        message["tool_call_id"] = Value::String(renamed);
                    }
                }
                message
            } else {
                message
            }
        })
        .collect()
}

/// 为重复的 `tool_call` id 生成唯一别名（保持原 id 前缀与字符合法性，≤256 字符）。
fn unique_tool_call_id(base: &str, seen: &BTreeSet<String>) -> String {
    let base: String = base.chars().take(240).collect();
    for suffix in 1u32.. {
        let candidate = format!("{base}_r{suffix}");
        if !seen.contains(&candidate) {
            return candidate;
        }
    }
    unreachable!("bounded suffix space cannot be exhausted")
}

pub(super) fn extract_openai_message_text(message: &Value) -> Option<String> {
    let content = message.get("content")?;

    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let parts = items
                .iter()
                .filter_map(|item| {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        return Some(text.to_string());
                    }
                    item.get("text")
                        .and_then(|value| value.get("value"))
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                })
                .collect::<Vec<_>>();

            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        }
        _ => None,
    }
}

/// P1-1 最小切片（public 纯函数）：解析 OpenAI assistant message 里的**全部** `tool_calls`。
///
/// 顺序与上游数组一致；缺失/非数组/单条畸形 ⇒ 该条跳过（绝不 panic）。
/// 单数版 `Self::extract_openai_tool_call` 只是本函数首元素的兼容包装，行为不变。
pub fn extract_openai_tool_calls(message: &Value) -> Vec<ToolCall> {
    let Some(raw_calls) = message.get("tool_calls").and_then(Value::as_array) else {
        return Vec::new();
    };
    raw_calls
        .iter()
        .filter_map(parse_single_openai_tool_call)
        .collect()
}

/// P1-1：复数解析的兼容包装（生产入口已统一改走 `extract_openai_tool_calls`，仅保留供单测验证）。
#[cfg(test)]
pub(super) fn extract_openai_tool_call(message: &Value) -> Option<ToolCall> {
    extract_openai_tool_calls(message).into_iter().next()
}

/// P1-1 最小切片：OpenAI 非流式响应含**多个** `tool_calls` 时不再静默丢弃。
///
/// D3a 之后 OpenAI 的三条非流式入口（decision / followup_sync / followup_sync_batch）都已
/// 整批上报给运行时批执行，**本告警失去真实触发点**（不再有调用被丢弃）；保留纯函数与其单测
/// 作为 D1a「静默截断」的回归凭证，待 D3b（流式站点批执行）落地后连同单测一并删除。
#[expect(dead_code, reason = "pre-existing helper")]
pub(super) fn warn_on_dropped_openai_tool_calls(stage: &str, message: &Value, kept: Option<&ToolCall>) {
    if let Some(line) = openai_dropped_tool_calls_warning(stage, message, kept) {
        provider_log(line);
    }
}

/// 组装「多调用被丢弃」的结构化告警行（纯函数，便于单测锁字段）。
///
/// 格式：`multi_tool_calls_dropped stage=<stage> received=<N> dropped=<N-1> dropped_names=[…] kept=Some("…")`
/// 语义：`stage` 区分 OpenAl 的两条非流式入口（decision / followup_sync），`dropped_names`
/// 列出**未执行**的调用名（模型侧可据此判断是不是自己给多了）。
///
/// D3a 之后仅由单测调用（生产入口不再丢弃），见 [`warn_on_dropped_openai_tool_calls`] 的说明。
pub(super) fn openai_dropped_tool_calls_warning(
    stage: &str,
    message: &Value,
    kept: Option<&ToolCall>,
) -> Option<String> {
    let calls = extract_openai_tool_calls(message);
    if calls.len() <= 1 {
        return None;
    }
    let dropped_names: Vec<&str> = calls.iter().skip(1).map(|call| call.name.as_str()).collect();
    Some(format!(
        "multi_tool_calls_dropped stage={stage} received={} dropped={} dropped_names={:?} kept={:?}",
        calls.len(),
        calls.len() - 1,
        dropped_names,
        kept.map(|call| call.name.as_str())
    ))
}

pub(super) fn parse_single_openai_tool_call(tool_call: &Value) -> Option<ToolCall> {
    let id = tool_call
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let function = tool_call.get("function")?;
    // 空洞防护（46040ae 意图收窄）：仅"空名 + 空参数"的上游空洞 tool call 按无工具调用
    // 处理，避免构造 name="" 的 ToolCall 向 normalize 抛错整轮失败；空名但参数非空时
    // 必须保留 name="" 的 ToolCall，交给 normalize_tool_directive 的修复路径
    // （infer_tool_name_from_arguments）收编，不得在此丢弃（否则修复路径不可达）。
    let raw_name = function.get("name").and_then(Value::as_str).unwrap_or("");
    let name = openai_original_tool_name(raw_name);
    let arguments = function
        .get("arguments")
        .and_then(Value::as_str)
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .map_or_else(|| json!({}), |v| if v.is_null() { json!({}) } else { v });
    if name.trim().is_empty() && is_hollow_tool_arguments(&arguments) {
        return None;
    }

    Some(ToolCall {
        call_id: id,
        name,
        arguments,
        plan: None,
    })
}

/// 空洞参数判定：与 runtime/stream_support.rs 的 `is_empty_tool_arguments` 语义一致
/// （空名 tool call 是否因"无参数"而判定为空洞、应被丢弃）。
pub(super) fn is_hollow_tool_arguments(arguments: &Value) -> bool {
    match arguments {
        Value::Null => true,
        Value::Object(map) => map.is_empty(),
        Value::String(raw) => {
            let trimmed = raw.trim();
            trimmed.is_empty() || trimmed == "{}" || trimmed == "null"
        }
        _ => false,
    }
}

pub(super) fn text_if_present(text: &str) -> Option<&str> {
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

pub(super) fn is_system_reminder_message(content: &str) -> bool {
    let trimmed = content.trim_start();
    trimmed.starts_with("<system-reminder>")
}

pub fn anthropic_system_payload(input: &[ProviderMessage]) -> Value {
    // Phase 2C：将稳定静态 System 基础指令与半动态 Developer 上下文拆分为独立 cache_control 断点，
    // 这样仅变更 Developer 段落（工作区/技能动态提示）时不会打穿第一段 System KV Cache。
    let system_part = input
        .iter()
        .filter(|m| matches!(m.role, ProviderRole::System))
        .filter(|m| !m.content.starts_with("Previous assistant reply:"))
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("

");
    let developer_part = input
        .iter()
        .filter(|m| matches!(m.role, ProviderRole::Developer))
        .filter(|m| {
            !m.content.starts_with("Previous assistant reply:")
                && !is_system_reminder_message(&m.content)
        })
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("

");

    let mut blocks = Vec::new();
    if !system_part.trim().is_empty() {
        blocks.push(json!({
            "type": "text",
            "text": system_part,
            "cache_control": { "type": "ephemeral" }
        }));
    }
    if !developer_part.trim().is_empty() {
        blocks.push(json!({
            "type": "text",
            "text": developer_part,
            "cache_control": { "type": "ephemeral" }
        }));
    }
    if blocks.is_empty() {
        Value::String(String::new())
    } else {
        Value::Array(blocks)
    }
}

pub fn build_anthropic_test_request_payload(system: &str, user_text: &str) -> Value {
    json!({
        "system": anthropic_system_payload(&[ProviderMessage::system(system)]),
        "messages": [
            {
                "role": "user",
                "content": user_text
            }
        ]
    })
}

pub fn extract_anthropic_usage_from_sse_payload(payload_str: &str) -> TokenUsage {
    for line in payload_str.lines() {
        if let Some(data) = line.strip_prefix("data: ") {
            if let Ok(v) = serde_json::from_str::<Value>(data) {
                if let Some(usage) = extract_anthropic_usage(&v) {
                    return usage;
                }
            }
        }
    }
    TokenUsage::default()
}

/// 构建 Anthropic API 的 messages 数组，按原始顺序包含：
/// - user 消息（含图片处理）
/// - "Previous assistant reply" 作为 assistant 角色消息
///
/// 这些消息会按它们在 input 中出现的先后顺序排列，确保对话历史连贯。
pub(super) fn anthropic_conversation_messages(request: &ProviderRequest) -> Vec<Value> {
    if !request.native_messages.is_empty()
        && request.native_messages.iter().all(|message| {
            matches!(
                message.get("role").and_then(Value::as_str),
                Some("user" | "assistant")
            ) && message.get("tool_calls").is_none()
                && message.get("reasoning_content").is_none()
        })
    {
        return coalesce_adjacent_user_messages(request.native_messages.clone());
    }

    let user_indexes: Vec<usize> = request
        .input
        .iter()
        .enumerate()
        .filter_map(|(i, m)| matches!(m.role, ProviderRole::User).then_some(i))
        .collect();
    let last_user_index = user_indexes.last().copied();

    let mut messages = Vec::new();
    for (index, message) in request.input.iter().enumerate() {
        match message.role {
            ProviderRole::User => {
                messages.push(json!({
                    "role": "user",
                    "content": anthropic_user_content(
                        message.content.as_str(),
                        is_last_user_with_images(index, last_user_index, &request.images),
                        &request.images,
                    )
                }));
            }
            ProviderRole::Developer => {
                // "Previous assistant reply" 作为 assistant 角色加入 messages 数组
                if let Some(reply) = message.content.strip_prefix("Previous assistant reply: ") {
                    messages.push(json!({
                        "role": "assistant",
                        "content": reply
                    }));
                } else if is_system_reminder_message(&message.content) {
                    // 易变运行时提醒作为 user <system-reminder> 加入对话尾部，避免污染 system 前缀缓存
                    messages.push(json!({
                        "role": "user",
                        "content": message.content
                    }));
                }
                // 其他稳定 Developer 消息继续留在 system text 中（由 anthropic_system_payload 处理）
            }
            ProviderRole::System => {
                // System 消息留在 system text 中
            }
        }
    }
    coalesce_adjacent_user_messages(messages)
}

/// 确定性合并相邻 `role: "user"` 消息（如 `[User_N, <system-reminder>, SkillInjection]`）：
/// 满足 Anthropic / 严格交替网关的 `user`/`assistant` 轮次约束，且 Turn N 与 Turn N+1 逐字节一致。
fn coalesce_adjacent_user_messages(messages: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    for msg in messages {
        let is_user = msg.get("role").and_then(Value::as_str) == Some("user");
        let prev_is_user = out
            .last()
            .and_then(|m| m.get("role").and_then(Value::as_str))
            == Some("user");
        if is_user && prev_is_user {
            if let Some(prev) = out.last_mut() {
                merge_user_content(prev, &msg);
                continue;
            }
        }
        out.push(msg);
    }
    out
}

fn merge_user_content(target: &mut Value, next: &Value) {
    let Some(next_content) = next.get("content") else {
        return;
    };
    let Some(target_obj) = target.as_object_mut() else {
        return;
    };
    match (target_obj.get_mut("content"), next_content) {
        (Some(Value::String(prev_s)), Value::String(next_s)) => {
            if !next_s.is_empty() {
                if !prev_s.is_empty() {
                    prev_s.push_str("\n\n");
                }
                prev_s.push_str(next_s);
            }
        }
        (Some(Value::Array(prev_arr)), Value::String(next_s)) => {
            if !next_s.is_empty() {
                prev_arr.push(json!({ "type": "text", "text": next_s }));
            }
            ensure_tool_results_first(prev_arr);
        }
        (Some(Value::String(prev_s)), Value::Array(next_arr)) => {
            let mut blocks = Vec::with_capacity(next_arr.len() + 1);
            if !prev_s.is_empty() {
                blocks.push(json!({ "type": "text", "text": prev_s.clone() }));
            }
            blocks.extend(next_arr.iter().cloned());
            ensure_tool_results_first(&mut blocks);
            target_obj.insert("content".to_string(), Value::Array(blocks));
        }
        (Some(Value::Array(prev_arr)), Value::Array(next_arr)) => {
            prev_arr.extend(next_arr.iter().cloned());
            ensure_tool_results_first(prev_arr);
        }
        _ => {}
    }
}


fn ensure_tool_results_first(blocks: &mut Vec<Value>) {
    let has_tool_result = blocks
        .iter()
        .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"));
    if !has_tool_result {
        return;
    }
    let mut tool_results = Vec::new();
    let mut others = Vec::new();
    for block in blocks.drain(..) {
        if block.get("type").and_then(Value::as_str) == Some("tool_result") {
            tool_results.push(block);
        } else {
            others.push(block);
        }
    }
    blocks.extend(tool_results);
    blocks.extend(others);
}

pub(super) fn extract_anthropic_text_blocks(content: &[Value]) -> String {
    content
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .map(str::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn extract_anthropic_thinking_value(content: &[Value]) -> Option<Value> {
    let blocks = content
        .iter()
        .filter_map(|block| {
            if block.get("type").and_then(Value::as_str) != Some("thinking") {
                return None;
            }

            block
                .get("thinking")
                .and_then(Value::as_str)
                .or_else(|| block.get("text").and_then(Value::as_str))?;
            Some(block.clone())
        })
        .collect::<Vec<_>>();

    if blocks.is_empty() {
        None
    } else {
        Some(Value::Array(blocks))
    }
}

pub(super) fn extract_anthropic_thinking_text(content: &[Value]) -> Option<String> {
    extract_anthropic_thinking_value(content)
        .as_ref()
        .and_then(extract_reasoning_text_from_value)
}

/// P1-1 最小切片（public 纯函数）：解析 Anthropic content blocks 里的**全部** `tool_use`。
///
/// 顺序按出现顺序；`text` / `thinking` 等其它块被忽略；畸形块跳过（绝不 panic）。
/// 单数版 `Self::extract_anthropic_tool_call` 只是本函数首元素的兼容包装，行为不变。
pub fn extract_anthropic_tool_calls(content: &[Value]) -> Vec<ToolCall> {
    content
        .iter()
        .filter_map(|block| {
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                return None;
            }
            Some(ToolCall {
                call_id: block.get("id").and_then(Value::as_str).map(str::to_string),
                name: block.get("name").and_then(Value::as_str)?.to_string(),
                arguments: block.get("input").cloned().unwrap_or_else(|| json!({})),
                plan: None,
            })
        })
        .collect()
}

/// P1-1：复数解析的兼容包装（既有调用点语义不变：只取首个）。
pub(super) fn extract_anthropic_tool_call(content: &[Value]) -> Option<ToolCall> {
    extract_anthropic_tool_calls(content).into_iter().next()
}

#[cfg(test)]
pub(super) fn openai_messages_with_tool_result(
    request: &ProviderRequest,
    accumulated_messages: &mut Vec<Value>,
    assistant_message: Option<&Value>,
    tool_call: &ToolCall,
    tool_result: &ToolResult,
) -> Vec<Value> {
    openai_messages_with_tool_result_with_vision(
        request,
        accumulated_messages,
        assistant_message,
        tool_call,
        tool_result,
        false,
    )
}

#[expect(clippy::fn_params_excessive_bools, reason = "image inclusion toggle")]
pub(super) fn openai_messages_with_tool_result_with_vision(
    request: &ProviderRequest,
    accumulated_messages: &mut Vec<Value>,
    assistant_message: Option<&Value>,
    tool_call: &ToolCall,
    tool_result: &ToolResult,
    supports_image_input: bool,
) -> Vec<Value> {
    let mut messages = if accumulated_messages.is_empty() {
        openai_request_messages(request)
    } else {
        accumulated_messages.clone()
    };

    messages.push(openai_assistant_message_for_tool_result(
        assistant_message,
        tool_call,
    ));

    messages.push(openai_followup_tool_result_message(tool_call, tool_result));
    if let Some(img_msg) = openai_tool_result_images_user_message(&[tool_result], supports_image_input) {
        messages.push(img_msg);
    }

    (*accumulated_messages).clone_from(&messages);

    messages
}

pub(super) fn openai_assistant_message_for_tool_result(
    assistant_message: Option<&Value>,
    tool_call: &ToolCall,
) -> Value {
    let Some(message) = assistant_message else {
        // 本地 planner 决策没有 reasoning_content；DeepSeek thinking 模式要求
        // 带 tool_calls 的 assistant 消息必须回传非空 reasoning_content，
        // 这里兜底填充占位文本（实测 API 只校验非空，不校验内容一致性）。
        return provider_native_assistant_tool_call_message_with_reasoning_value(
            None,
            Some(&Value::String(TOOL_CALL_REASONING_PLACEHOLDER.to_string())),
            tool_call,
        );
    };

    let mut normalized = normalize_openai_assistant_message(message);
    let filtered_tool_calls = normalized
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|calls| {
            calls
                .iter()
                .filter(|call| openai_tool_call_matches_executed_call(call, tool_call))
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    if filtered_tool_calls.is_empty()
        || tool_call
            .call_id
            .as_deref()
            .is_none_or(str::is_empty)
    {
        return provider_native_assistant_tool_call_message_with_reasoning_value(
            normalized.get("content").and_then(Value::as_str),
            Some(&normalized_reasoning_or_placeholder(&normalized)),
            tool_call,
        );
    }

    normalized["tool_calls"] = Value::Array(filtered_tool_calls);
    normalized
}

/// 提取 assistant 消息中的 reasoning_content；为空或缺失时用占位文本兜底，
/// 保证 DeepSeek thinking 模式的工具调用回传始终非空。
/// 结构化 reasoning（数组）是合法值，原样保留。
pub(super) fn normalized_reasoning_or_placeholder(normalized: &Value) -> Value {
    match normalized.get("reasoning_content") {
        Some(value @ Value::String(text)) if !text.trim().is_empty() => value.clone(),
        Some(Value::Null | Value::String(_)) | None => Value::String(TOOL_CALL_REASONING_PLACEHOLDER.to_string()),
        Some(other) => other.clone(),
    }
}

pub(super) fn openai_tool_call_matches_executed_call(call: &Value, executed_call: &ToolCall) -> bool {
    if let Some(executed_call_id) = executed_call.call_id.as_deref() {
        return call.get("id").and_then(Value::as_str) == Some(executed_call_id);
    }

    call.get("function")
        .and_then(|function| function.get("name"))
        .and_then(Value::as_str)
        .map(openai_original_tool_name)
        .as_deref()
        == Some(executed_call.name.as_str())
}

pub(super) fn openai_request_messages(request: &ProviderRequest) -> Vec<Value> {
    if !request.native_messages.is_empty() {
        return request.native_messages.clone();
    }

    let user_indexes = request
        .input
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            if matches!(message.role, ProviderRole::User) {
                Some(index)
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    let last_user_index = user_indexes.last().copied();

    request
        .input
        .iter()
        .enumerate()
        .map(|(index, message)| {
            // PA-174 F4：历史 assistant 轮在 `context.rs` 侧被降级成 `Developer` + 文本
            // 前缀；Anthropic 路径早已剥前缀还原成 `assistant`（见 `anthropic_chat_messages`），
            // OpenAI 路径此前不还原 ⇒ 历史退化成「一串 system 消息」。此处做**同一还原**，
            // 顺序不变；不带该前缀的 Developer / System 仍按 system 发送。
            if let Some(reply) = history_assistant_reply(message) {
                return json!({
                    "role": "assistant",
                    "content": reply
                });
            }
            if matches!(message.role, ProviderRole::Developer)
                && is_system_reminder_message(&message.content)
            {
                return json!({
                    "role": "user",
                    "content": message.content
                });
            }
            json!({
                "role": to_chat_role(&message.role),
                "content": openai_message_content(message.content.as_str(), is_last_user_with_images(index, last_user_index, &request.images), &request.images)
            })
        })
        .collect::<Vec<_>>()
}

/// PA-174 F4：历史 assistant 轮的降级形态是 `ProviderRole::Developer` + 前缀文本
/// （`context.rs` 的 `to_provider_history_message`）；返回**去前缀正文**，非该形态返回 None。
///
/// 前缀字面量与 Anthropic 路径（`anthropic_chat_messages`）的剥离点保持一致——两条协议
/// 必须还原出同一条 assistant 历史，否则同一份历史在 openai-completions / anthropic 下
/// 会走两套语义。
pub(super) fn history_assistant_reply(message: &ProviderMessage) -> Option<&str> {
    if !matches!(message.role, ProviderRole::Developer) {
        return None;
    }
    message.content.strip_prefix("Previous assistant reply: ")
}

pub(super) fn is_last_user_with_images(
    index: usize,
    last_user_index: Option<usize>,
    images: &[TurnInputImage],
) -> bool {
    !images.is_empty() && Some(index) == last_user_index
}

#[expect(clippy::fn_params_excessive_bools, reason = "image inclusion toggle")]
pub(super) fn openai_message_content(content: &str, include_images: bool, images: &[TurnInputImage]) -> Value {
    if !include_images {
        return Value::String(content.to_string());
    }

    Value::Array(openai_user_content_blocks(content, images))
}

pub(super) fn openai_user_content_blocks(content: &str, images: &[TurnInputImage]) -> Vec<Value> {
    let mut blocks = Vec::new();
    if !content.trim().is_empty() {
        blocks.push(json!({
            "type": "text",
            "text": content
        }));
    }

    blocks.extend(images.iter().map(|image| {
        json!({
            "type": "image_url",
            "image_url": {
                "url": image.data_url
            }
        })
    }));
    blocks
}

#[expect(clippy::fn_params_excessive_bools, reason = "image inclusion toggle")]
pub(super) fn anthropic_user_content(content: &str, include_images: bool, images: &[TurnInputImage]) -> Value {
    if !include_images {
        return Value::String(content.to_string());
    }

    let mut blocks = Vec::new();
    if !content.trim().is_empty() {
        blocks.push(json!({
            "type": "text",
            "text": content
        }));
    }

    for image in images {
        let Some(base64_data) = image.base64_data() else {
            continue;
        };

        blocks.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": image.mime_type,
                "data": base64_data
            }
        }));
    }

    Value::Array(blocks)
}

pub fn provider_native_user_message(content: &str) -> Value {
    json!({
        "role": "user",
        "content": content
    })
}

pub fn provider_native_assistant_message(content: &str) -> Value {
    provider_native_assistant_message_with_reasoning(content, None)
}

pub fn provider_native_assistant_message_with_reasoning(
    content: &str,
    reasoning_content: Option<&str>,
) -> Value {
    provider_native_assistant_message_with_reasoning_value(
        content,
        reasoning_content
            .map(|value| Value::String(value.to_string()))
            .as_ref(),
    )
}

pub fn provider_native_assistant_message_with_reasoning_value(
    content: &str,
    reasoning_content: Option<&Value>,
) -> Value {
    json!({
        "role": "assistant",
        "content": content,
        "reasoning_content": reasoning_content
    })
}

pub fn provider_native_assistant_tool_call_message(
    content: Option<&str>,
    reasoning_content: Option<&str>,
    tool_call: &ToolCall,
) -> Value {
    provider_native_assistant_tool_call_message_with_reasoning_value(
        content,
        reasoning_content
            .map(|value| Value::String(value.to_string()))
            .as_ref(),
        tool_call,
    )
}

pub fn provider_native_assistant_tool_call_message_with_reasoning_value(
    content: Option<&str>,
    reasoning_content: Option<&Value>,
    tool_call: &ToolCall,
) -> Value {
    provider_native_assistant_tool_calls_message_with_reasoning_value(
        content,
        reasoning_content,
        std::slice::from_ref(tool_call),
    )
}

/// 批量版 OpenAI native assistant tool_calls 消息：单条 assistant 承载整批 `tool_calls`，
/// 不为并行调用克隆 N 份 `content` 与 `reasoning_content`。
pub fn provider_native_assistant_tool_calls_message_with_reasoning_value(
    content: Option<&str>,
    reasoning_content: Option<&Value>,
    tool_calls: &[ToolCall],
) -> Value {
    json!({
        "role": "assistant",
        "content": content,
        "reasoning_content": reasoning_content,
        "tool_calls": openai_tool_calls_payload(tool_calls),
    })
}

pub fn provider_native_assistant_tool_call_message_for_protocol(
    protocol: &ProviderProtocol,
    content: Option<&str>,
    reasoning_content: Option<&Value>,
    tool_call: &ToolCall,
) -> Value {
    provider_native_assistant_tool_calls_message_for_protocol(
        protocol,
        content,
        reasoning_content,
        std::slice::from_ref(tool_call),
    )
}

/// 批量版按协议构造 native assistant 工具调用消息：
/// - OpenAI：`role = "assistant"` + `tool_calls: [...]`；
/// - Anthropic：`role = "assistant"` + `[thinking?, text?, tool_use...]`。
pub fn provider_native_assistant_tool_calls_message_for_protocol(
    protocol: &ProviderProtocol,
    content: Option<&str>,
    reasoning_content: Option<&Value>,
    tool_calls: &[ToolCall],
) -> Value {
    if !protocol.is_anthropic() {
        return provider_native_assistant_tool_calls_message_with_reasoning_value(
            content,
            reasoning_content,
            tool_calls,
        );
    }

    let mut blocks = reasoning_content
        .map(anthropic_reasoning_blocks)
        .unwrap_or_default();
    if let Some(content) = content.filter(|content| !content.trim().is_empty()) {
        blocks.push(json!({
            "type": "text",
            "text": content
        }));
    }
    for tool_call in tool_calls {
        blocks.push(json!({
            "type": "tool_use",
            "id": tool_call.call_id.clone().unwrap_or_else(|| "toolu_local".to_string()),
            "name": tool_call.name,
            "input": tool_call.arguments
        }));
    }
    json!({
        "role": "assistant",
        "content": blocks
    })
}

pub fn provider_native_tool_result_message(
    tool_call: &ToolCall,
    tool_result: &ToolResult,
) -> Value {
    json!({
        "role": "tool",
        "tool_call_id": tool_call.call_id.clone().unwrap_or_else(|| "tool_call_local".to_string()),
        "content": tool_result.output.clone()
    })
}

pub fn provider_native_tool_result_message_for_protocol(
    protocol: &ProviderProtocol,
    tool_call: &ToolCall,
    tool_result: &ToolResult,
) -> Value {
    provider_native_tool_results_messages_for_protocol(protocol, &[(tool_call, tool_result)])
        .into_iter()
        .next()
        .unwrap_or(Value::Null)
}

/// 批量版按协议构造工具结果回填消息：
/// - OpenAI：每个 `(call, result)` 产出一条 `role = "tool"`；
/// - Anthropic：同一批所有 `tool_result` 聚合进**单条** `role = "user"` 消息，满足
///   `1 assistant(N tool_use) -> 1 user(N tool_result)` 配对约束。
pub fn provider_native_tool_results_messages_for_protocol(
    protocol: &ProviderProtocol,
    pairs: &[(&ToolCall, &ToolResult)],
) -> Vec<Value> {
    provider_native_tool_results_messages_for_protocol_with_vision(protocol, pairs, true)
}

#[expect(clippy::fn_params_excessive_bools, reason = "image inclusion toggle")]
pub fn provider_native_tool_results_messages_for_protocol_with_vision(
    protocol: &ProviderProtocol,
    pairs: &[(&ToolCall, &ToolResult)],
    supports_image_input: bool,
) -> Vec<Value> {
    if pairs.is_empty() {
        return Vec::new();
    }
    if !protocol.is_anthropic() {
        let mut out: Vec<Value> = pairs
            .iter()
            .map(|(tool_call, tool_result)| provider_native_tool_result_message(tool_call, tool_result))
            .collect();
        let results: Vec<&ToolResult> = pairs.iter().map(|(_, r)| *r).collect();
        if let Some(img_msg) = openai_tool_result_images_user_message(&results, supports_image_input) {
            out.push(img_msg);
        }
        return out;
    }

    let blocks: Vec<Value> = pairs
        .iter()
        .map(|(tool_call, tool_result)| {
            json!({
                "type": "tool_result",
                "tool_use_id": tool_call.call_id.clone().unwrap_or_else(|| "toolu_local".to_string()),
                "content": anthropic_tool_result_content_with_vision(tool_result, supports_image_input),
                "is_error": tool_result.status != "ok"
            })
        })
        .collect();
    vec![json!({
        "role": "user",
        "content": blocks
    })]
}

pub(super) fn anthropic_native_assistant_message(content: &[Value]) -> Value {
    json!({
        "role": "assistant",
        "content": content
    })
}

pub(super) fn anthropic_native_assistant_message_from_parts(
    output_text: &str,
    reasoning_content: Option<&Value>,
) -> Value {
    let mut content = reasoning_content
        .map(anthropic_reasoning_blocks)
        .unwrap_or_default();
    if !output_text.trim().is_empty() {
        content.push(json!({
            "type": "text",
            "text": output_text
        }));
    }
    anthropic_native_assistant_message(&content)
}

#[cfg(test)]
pub(super) fn anthropic_tool_result_content(tool_result: &ToolResult) -> Value {
    anthropic_tool_result_content_with_vision(tool_result, false)
}

#[expect(clippy::fn_params_excessive_bools, reason = "image inclusion toggle")]
pub(super) fn anthropic_tool_result_content_with_vision(
    tool_result: &ToolResult,
    supports_image_input: bool,
) -> Value {
    let content = pony_protocol::tool_pruner::prune_tool_result_with_budget(
        &tool_result.output,
        PruneBudget::PROVIDER_FOLLOWUP,
    );
    let mut blocks = vec![json!({
        "type": "text",
        "text": content
    })];
    if supports_image_input {
        for image in &tool_result.images {
            if let Some((_, data)) = image.data_url.split_once(',') {
                if !data.is_empty() {
                    blocks.push(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": image.mime_type,
                            "data": data
                        }
                    }));
                }
            }
        }
    }
    Value::Array(blocks)
}

/// Companion `user` multimodal message carrying OpenAI tool result images.
/// Never attach images to `assistant` messages.
#[expect(clippy::fn_params_excessive_bools, reason = "image inclusion toggle")]
pub(super) fn openai_tool_result_images_user_message(
    tool_results: &[&ToolResult],
    supports_image_input: bool,
) -> Option<Value> {
    if !supports_image_input {
        return None;
    }
    let mut content: Vec<Value> = Vec::new();
    for result in tool_results {
        for image in &result.images {
            if image.data_url.is_empty() {
                continue;
            }
            let label = image.path.as_deref().map_or_else(
                || format!("Tool `{}` image:", result.tool_name),
                |p| format!("Tool `{}` image ({p}):", result.tool_name),
            );
            content.push(json!({ "type": "text", "text": label }));
            content.push(json!({
                "type": "image_url",
                "image_url": { "url": image.data_url }
            }));
        }
    }
    if content.is_empty() {
        return None;
    }
    Some(json!({
        "role": "user",
        "content": content
    }))
}

// 工具结果修剪预算与格式单一真源在 `pony_protocol::tool_pruner`（ADR 0123）：
// provider 同轮 follow-up 与跨轮 transcript 回放共享同一 `PRUNE_MARKER` 首尾修剪原语，
// 确保字节级前缀稳定。
/// DeepSeek thinking 模式要求带 tool_calls 的 assistant 消息回传非空
/// reasoning_content（实测 API 只校验非空，不校验内容一致性）。
/// 本地 planner 决策等来源没有该字段时用此占位文本兜底。
pub(super) const TOOL_CALL_REASONING_PLACEHOLDER: &str = "工具调用前的思考过程已省略。";
pub(super) fn openai_followup_tool_result_message(tool_call: &ToolCall, tool_result: &ToolResult) -> Value {
    json!({
        "role": "tool",
        "tool_call_id": tool_call.call_id.clone().unwrap_or_else(|| "tool_call_local".to_string()),
        "content": openai_followup_tool_result_content(tool_result)
    })
}

pub(super) fn openai_followup_tool_result_content(tool_result: &ToolResult) -> String {
    pony_protocol::tool_pruner::prune_tool_result_with_budget(
        &tool_result.output,
        PruneBudget::PROVIDER_FOLLOWUP,
    )
    .into_owned()
}

pub(super) fn local_tool_followup_summary(tool_result: &ToolResult) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(&tool_result.output) {
        if let Some(summary_text) = value
            .get("summary")
            .and_then(|summary| summary.get("text"))
            .and_then(Value::as_str)
        {
            return summary_text.to_string();
        }

        if let Some(plan_summary) = value
            .get("plan")
            .and_then(|plan| plan.get("summary"))
            .and_then(Value::as_str)
        {
            return plan_summary.to_string();
        }

        return summarize_json_value(&value).to_string();
    }

    format!(
        "status={}；tool={}；chars={}",
        tool_result.status,
        tool_result.tool_name,
        tool_result.output.chars().count()
    )
}

pub(super) fn summarize_json_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => json!({
            "kind": "json_object",
            "key_count": map.len(),
            "keys": map.keys().take(12).cloned().collect::<Vec<_>>()
        }),
        Value::Array(items) => json!({
            "kind": "json_array",
            "length": items.len(),
            "first_item_kind": items.first().map_or("empty", json_value_kind)
        }),
        Value::String(_) => json!({ "kind": "json_string" }),
        Value::Number(_) => json!({ "kind": "json_number" }),
        Value::Bool(_) => json!({ "kind": "json_boolean" }),
        Value::Null => json!({ "kind": "json_null" }),
    }
}

pub(super) fn json_value_kind(value: &Value) -> &'static str {
    match value {
        Value::Object(_) => "object",
        Value::Array(_) => "array",
        Value::String(_) => "string",
        Value::Number(_) => "number",
        Value::Bool(_) => "boolean",
        Value::Null => "null",
    }
}

#[cfg(test)]
pub(super) fn anthropic_messages_with_tool_result(
    request: &ProviderRequest,
    accumulated_messages: &mut Vec<Value>,
    assistant_message: Option<&Value>,
    tool_call: &ToolCall,
    tool_result: &ToolResult,
) -> Vec<Value> {
    anthropic_messages_with_tool_result_with_vision(
        request,
        accumulated_messages,
        assistant_message,
        tool_call,
        tool_result,
        false,
    )
}

#[expect(clippy::fn_params_excessive_bools, reason = "image inclusion toggle")]
pub(super) fn anthropic_messages_with_tool_result_with_vision(
    request: &ProviderRequest,
    accumulated_messages: &mut Vec<Value>,
    assistant_message: Option<&Value>,
    tool_call: &ToolCall,
    tool_result: &ToolResult,
    supports_image_input: bool,
) -> Vec<Value> {
    let mut messages = if accumulated_messages.is_empty() {
        anthropic_conversation_messages(request)
    } else {
        accumulated_messages.clone()
    };
    let assistant_content =
        anthropic_assistant_content_for_tool_result(assistant_message, tool_call);

    messages.push(json!({
        "role": "assistant",
        "content": assistant_content
    }));

    messages.push(json!({
        "role": "user",
        "content": [
            {
                "type": "tool_result",
                "tool_use_id": tool_call.call_id.clone().unwrap_or_else(|| "toolu_local".to_string()),
                "content": anthropic_tool_result_content_with_vision(tool_result, supports_image_input),
                "is_error": tool_result.status != "ok"
            }
        ]
    }));

    (*accumulated_messages).clone_from(&messages);

    messages
}

// ───────────────────────── D1b（P1-1 切片一）：批量工具结果的**纯函数**回填构造器 ─────────────
//
// 为什么单列一套（而不是改旧 1:1 构造器）：旧路径被 8 个 provider 入口与两条运行时循环直接调用，
// 改签名等于把「批量执行」的风险提前注入当前行为。这里只**新增**纯函数，供后续波次的批量执行
// 调用；单调用路径继续走旧构造器，行为逐字不变。
//
// 回填形态（唯一会让上游 400 的地方，务必按此）：
// - OpenAI：1 条 assistant（**全部** tool_calls）+ N 条 `role="tool"`（各带 tool_call_id）；
// - Anthropic：1 条 assistant（**全部** tool_use）+ 1 条 `role="user"`，其 content 为 N 个
//   `tool_result` 块。**绝不**为每个调用各发一条 assistant。

/// OpenAI 的 `tool_calls` 数组载荷（保序，index 按位置补齐）。
pub(super) fn openai_tool_calls_payload(calls: &[ToolCall]) -> Vec<Value> {
    calls
        .iter()
        .map(|call| {
            json!({
                "id": call.call_id.clone().unwrap_or_else(|| "tool_call_local".to_string()),
                "type": "function",
                "function": {
                    "name": openai_safe_tool_name(&call.name),
                    "arguments": call.arguments.to_string()
                }
            })
        })
        .collect()
}

/// 批量版 assistant 消息：**一条**消息承载全部 `tool_calls`。
pub fn openai_assistant_message_for_tool_results(
    assistant_message: Option<&Value>,
    calls: &[ToolCall],
) -> Value {
    let Some(message) = assistant_message else {
        return json!({
            "role": "assistant",
            "content": Value::Null,
            "reasoning_content": Value::String(TOOL_CALL_REASONING_PLACEHOLDER.to_string()),
            "tool_calls": openai_tool_calls_payload(calls)
        });
    };

    let mut normalized = normalize_openai_assistant_message(message);
    let matched: Vec<Value> = normalized
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|raw| {
            raw.iter()
                .filter(|item| {
                    calls
                        .iter()
                        .any(|call| openai_tool_call_matches_executed_call(item, call))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    // 上游原始消息已含**全部**待回填调用 ⇒ 原样（去掉无关/未执行的调用，防串号）。
    if matched.len() == calls.len() && !calls.is_empty() {
        normalized["tool_calls"] = Value::Array(matched);
        normalized["role"] = Value::String("assistant".to_string());
        return normalized;
    }

    // 否则按执行列表重建（顺序 = 执行顺序）。
    json!({
        "role": "assistant",
        "content": normalized.get("content").cloned().unwrap_or(Value::Null),
        "reasoning_content": normalized_reasoning_or_placeholder(&normalized),
        "tool_calls": openai_tool_calls_payload(calls)
    })
}

/// D1b：构造 **1 assistant + N tool 消息** 的 OpenAI 回填序列（纯函数，不触网、无全局态）。
///
/// - `messages`：已经解析好的基础消息（原样前置，函数不读 `ProviderRequest`）；
/// - `assistant`：上游 assistant 消息（含 tool_calls；缺失时按 `calls` 合成）；
/// - 长度不匹配（`calls.len() != results.len()`）⇒ `Err`（消息里带两个真实长度）。
pub fn openai_messages_with_tool_results(
    messages: &[Value],
    assistant: &Value,
    calls: &[ToolCall],
    results: &[ToolResult],
) -> Result<Vec<Value>, String> {
    openai_messages_with_tool_results_with_vision(messages, assistant, calls, results, false)
}

#[expect(clippy::fn_params_excessive_bools, reason = "image inclusion toggle")]
pub fn openai_messages_with_tool_results_with_vision(
    messages: &[Value],
    assistant: &Value,
    calls: &[ToolCall],
    results: &[ToolResult],
    supports_image_input: bool,
) -> Result<Vec<Value>, String> {
    if calls.len() != results.len() {
        return Err(format!(
            "tool_calls/tool_results length mismatch: calls={} results={}",
            calls.len(),
            results.len()
        ));
    }

    let mut out: Vec<Value> = messages.to_vec();
    out.push(openai_assistant_message_for_tool_results(
        Some(assistant),
        calls,
    ));
    let result_refs: Vec<&ToolResult> = results.iter().collect();
    for (call, result) in calls.iter().zip(results.iter()) {
        out.push(openai_followup_tool_result_message(call, result));
    }
    if let Some(img_msg) = openai_tool_result_images_user_message(&result_refs, supports_image_input) {
        out.push(img_msg);
    }
    Ok(out)
}

/// Anthropic 批量版 assistant content：一条 assistant 消息的 content 含**全部** tool_use 块。
pub(super) fn anthropic_assistant_content_for_tool_results(
    assistant_message: Option<&Value>,
    calls: &[ToolCall],
) -> Vec<Value> {
    let all_ids: Vec<&str> = calls
        .iter()
        .map(|call| call.call_id.as_deref().unwrap_or("toolu_local"))
        .collect();

    // 上游 content 已含全部 tool_use 块 ⇒ 原样使用（保留 text/thinking 块与 id）。
    if let Some(content) = assistant_message
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array)
        .filter(|content| {
            all_ids.iter().all(|id| {
                content.iter().any(|block| {
                    block.get("type").and_then(Value::as_str) == Some("tool_use")
                        && block.get("id").and_then(Value::as_str) == Some(*id)
                })
            })
        })
    {
        return content.clone();
    }

    let mut content = assistant_message
        .and_then(|message| message.get("reasoning_content"))
        .map(anthropic_reasoning_blocks)
        .unwrap_or_default();
    if let Some(text) = assistant_message
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    {
        content.push(json!({ "type": "text", "text": text }));
    }
    if content.is_empty() {
        content.push(json!({ "type": "text", "text": "" }));
    }
    for call in calls {
        content.push(json!({
            "type": "tool_use",
            "id": call.call_id.clone().unwrap_or_else(|| "toolu_local".to_string()),
            "name": call.name,
            "input": call.arguments
        }));
    }
    content
}

/// D1b：构造 **1 assistant（全部 tool_use）+ 1 user（N 个 tool_result）** 的 Anthropic 回填序列。
///
/// 红线：**绝不能**为每个调用各发一条 assistant（上游会以「同内容重复 + tool_use id 失配」400）。
/// 长度不匹配 ⇒ `Err`（消息里带两个真实长度）。
pub fn anthropic_messages_with_tool_results(
    messages: &[Value],
    assistant: &Value,
    calls: &[ToolCall],
    results: &[ToolResult],
) -> Result<Vec<Value>, String> {
    anthropic_messages_with_tool_results_with_vision(messages, assistant, calls, results, false)
}

#[expect(clippy::fn_params_excessive_bools, reason = "image inclusion toggle")]
pub fn anthropic_messages_with_tool_results_with_vision(
    messages: &[Value],
    assistant: &Value,
    calls: &[ToolCall],
    results: &[ToolResult],
    supports_image_input: bool,
) -> Result<Vec<Value>, String> {
    if calls.len() != results.len() {
        return Err(format!(
            "tool_calls/tool_results length mismatch: calls={} results={}",
            calls.len(),
            results.len()
        ));
    }

    let mut out: Vec<Value> = messages.to_vec();
    out.push(json!({
        "role": "assistant",
        "content": anthropic_assistant_content_for_tool_results(Some(assistant), calls)
    }));
    let blocks: Vec<Value> = calls
        .iter()
        .zip(results.iter())
        .map(|(call, result)| {
            json!({
                "type": "tool_result",
                "tool_use_id": call.call_id.clone().unwrap_or_else(|| "toolu_local".to_string()),
                "content": anthropic_tool_result_content_with_vision(result, supports_image_input),
                "is_error": result.status != "ok"
            })
        })
        .collect();
    out.push(json!({ "role": "user", "content": blocks }));
    Ok(out)
}

/// D2：批量回填的 OpenAI chat 转录（基础转录 + 1 assistant + N tool），并写回累积转录。
///
/// 基础转录口径与 1:1 路径一致：`accumulated_messages` 为空时用请求自带的消息，
/// 否则在其后追加；构造完成后 `accumulated_messages` 更新为本次完整转录。
#[expect(clippy::fn_params_excessive_bools, reason = "image inclusion toggle")]
pub(super) fn openai_followup_messages_for_tool_results_with_vision(
    request: &ProviderRequest,
    accumulated_messages: &mut Vec<Value>,
    assistant_message: Option<&Value>,
    calls: &[ToolCall],
    results: &[ToolResult],
    supports_image_input: bool,
) -> Result<Vec<Value>, String> {
    let base = if accumulated_messages.is_empty() {
        openai_request_messages(request)
    } else {
        accumulated_messages.clone()
    };
    // D1b 构造器要求 `&Value`：缺失 assistant 时用 `Null` 触发「按 calls 重建」分支
    // （与 1:1 路径 `assistant_message=None` 的合成形态一致）。
    let assistant = assistant_message.cloned().unwrap_or(Value::Null);
    let messages = normalize_openai_messages(openai_messages_with_tool_results_with_vision(
        &base,
        &assistant,
        calls,
        results,
        supports_image_input,
    )?);
    (*accumulated_messages).clone_from(&messages);
    Ok(messages)
}

/// D2：批量回填的 Anthropic 转录（基础转录 + 1 assistant 含全部 tool_use + 1 user 含 N 个
/// `tool_result`），并写回累积转录。基础转录口径与 1:1 路径一致。
#[expect(clippy::fn_params_excessive_bools, reason = "image inclusion toggle")]
pub(super) fn anthropic_followup_messages_for_tool_results_with_vision(
    request: &ProviderRequest,
    accumulated_messages: &mut Vec<Value>,
    assistant_message: Option<&Value>,
    calls: &[ToolCall],
    results: &[ToolResult],
    supports_image_input: bool,
) -> Result<Vec<Value>, String> {
    let base = if accumulated_messages.is_empty() {
        anthropic_conversation_messages(request)
    } else {
        accumulated_messages.clone()
    };
    let assistant = assistant_message.cloned().unwrap_or(Value::Null);
    let messages = anthropic_messages_with_tool_results_with_vision(
        &base,
        &assistant,
        calls,
        results,
        supports_image_input,
    )?;
    (*accumulated_messages).clone_from(&messages);
    Ok(messages)
}

pub(super) fn anthropic_assistant_content_for_tool_result(
    assistant_message: Option<&Value>,
    tool_call: &ToolCall,
) -> Vec<Value> {
    let call_id = tool_call.call_id.as_deref().unwrap_or("toolu_local");
    if let Some(content) = assistant_message
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array)
        .filter(|content| {
            content.iter().any(|block| {
                block.get("type").and_then(Value::as_str) == Some("tool_use")
                    && block.get("id").and_then(Value::as_str) == Some(call_id)
            })
        })
    {
        return content.clone();
    }

    let mut content = assistant_message
        .and_then(|message| message.get("reasoning_content"))
        .map(anthropic_reasoning_blocks)
        .unwrap_or_default();
    if let Some(text) = assistant_message
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    {
        content.push(json!({
            "type": "text",
            "text": text
        }));
    }
    if content.is_empty() {
        content.push(json!({
            "type": "text",
            "text": ""
        }));
    }
    content.push(json!({
        "type": "tool_use",
        "id": tool_call.call_id.clone().unwrap_or_else(|| "toolu_local".to_string()),
        "name": tool_call.name,
        "input": tool_call.arguments
    }));
    content
}

pub(super) fn anthropic_reasoning_blocks(reasoning_value: &Value) -> Vec<Value> {
    match reasoning_value {
        Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                if item.get("type").and_then(Value::as_str) == Some("thinking") {
                    return Some(item.clone());
                }

                extract_reasoning_text_from_value(item).map(|text| {
                    json!({
                        "type": "thinking",
                        "thinking": text,
                    })
                })
            })
            .collect(),
        Value::String(text) if !text.trim().is_empty() => vec![json!({
            "type": "thinking",
            "thinking": text
        })],
        _ => extract_reasoning_text_from_value(reasoning_value)
            .filter(|text| !text.trim().is_empty())
            .map(|text| {
                vec![json!({
                    "type": "thinking",
                    "thinking": text
                })]
            })
            .unwrap_or_default(),
    }
}

#[expect(dead_code, reason = "pre-existing helper")]
pub(super) fn extract_chat_output_text(payload: &Value) -> Option<String> {
    let message = payload
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))?;
    let content = message.get("content")?;

    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let parts = items
                .iter()
                .filter_map(|item| {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        return Some(text.to_string());
                    }
                    item.get("text")
                        .and_then(|value| value.get("value"))
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                })
                .collect::<Vec<_>>();

            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        }
        _ => None,
    }
}

pub(super) fn extract_openai_message_reasoning_content(message: &Value) -> Option<String> {
    extract_openai_message_reasoning_value(message)
        .as_ref()
        .and_then(extract_reasoning_text_from_value)
}

pub(super) fn extract_openai_message_reasoning_value(message: &Value) -> Option<Value> {
    message.get("reasoning_content").cloned()
}

pub(super) fn extract_reasoning_text_from_value(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let parts = items
                .iter()
                .filter_map(|item| {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        return Some(text.to_string());
                    }
                    item.get("text")
                        .and_then(|nested| nested.get("value"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect::<Vec<_>>();

            if parts.is_empty() {
                None
            } else {
                Some(parts.join(""))
            }
        }
        _ => None,
    }
}

pub(super) fn openai_original_tool_name(name: &str) -> String {
    name.replace("__dot__", ".")
}

pub(super) fn extract_anthropic_output_text(payload: &Value) -> Option<String> {
    let parts = payload
        .get("content")?
        .as_array()?
        .iter()
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .map(ToString::to_string)
        .collect::<Vec<_>>();

    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

pub(super) fn extract_anthropic_usage(payload: &Value) -> Option<TokenUsage> {
    let usage = payload
        .get("usage")
        .or_else(|| {
            payload
                .get("message")
                .and_then(|message| message.get("usage"))
        })
        .or_else(|| payload.get("delta").and_then(|delta| delta.get("usage")))?;

    let cache_hit = usage
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .map(|v| (v, "usage.cache_read_input_tokens"));
    // wave-54 C4：anthropic 的 `input_tokens` 既不含 cache_read 也不含 cache_creation，
    // 后者仅参与 context_input 归一（不计入 cache 命中上报）。
    let cache_creation_input_tokens = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64);

    Some(normalize_token_usage(TokenUsage {
        input_tokens: usage.get("input_tokens").and_then(Value::as_u64),
        cache_hit_input_tokens: cache_hit.map(|(v, _)| v),
        cache_hit_source: cache_hit.map(|(_, s)| s.to_string()),
        reasoning_tokens: None,
        output_tokens: usage.get("output_tokens").and_then(Value::as_u64),
        total_tokens: usage.get("total_tokens").and_then(Value::as_u64),
        cache_creation_input_tokens,
        // wave-54 C3：上游 usage 真值。
        origin: Some(USAGE_ORIGIN_PROVIDER),
    }))
}

#[expect(dead_code, reason = "pre-existing helper")]
pub(super) fn extract_anthropic_delta_text(payload: &Value) -> Option<String> {
    let delta = payload.get("delta")?;
    let delta_type = delta.get("type").and_then(Value::as_str)?;

    if delta_type != "text_delta" {
        return None;
    }

    delta
        .get("text")
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

#[cfg(test)]
mod phase3_wire_format_tests {
    use super::*;

    #[test]
    fn anthropic_payload_never_exceeds_four_cache_control_breakpoints() {
        fn count_cache_control(v: &Value) -> usize {
            match v {
                Value::Object(map) => {
                    let own = usize::from(map.contains_key("cache_control"));
                    own + map.values().map(count_cache_control).sum::<usize>()
                }
                Value::Array(arr) => arr.iter().map(count_cache_control).sum(),
                _ => 0,
            }
        }
        let msgs = vec![
            ProviderMessage::system("static base system"),
            ProviderMessage::developer("dynamic developer context"),
        ];
        let system = anthropic_system_payload(&msgs);
        assert_eq!(system.as_array().unwrap().len(), 2, "System and Developer should be split into 2 blocks");

        let mut body = json!({
            "model": "claude-sonnet-4-5",
            "system": system,
            "tools": [{ "name": "ls", "input_schema": { "type": "object" }, "cache_control": { "type": "ephemeral" } }],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "hi", "cache_control": { "type": "ephemeral" } }] },
                { "role": "assistant", "content": "hello" },
                { "role": "user", "content": "next" }
            ]
        });
        attach_anthropic_messages_cache_breakpoint(&mut body);
        assert!(
            body["messages"][0]["content"][0].get("cache_control").is_none(),
            "stale cache_control on earlier message must be stripped"
        );
        let total = count_cache_control(&body);
        assert!(total <= 4, "Anthropic enforces max 4 cache_control breakpoints, got {total}");
    }

    fn test_selection() -> ResolvedProviderSelection {
        ResolvedProviderSelection {
            requested_name: "ponyllm".to_string(),
            provider_name: "ponyllm".to_string(),
            protocol: ProviderProtocol::OpenAiCompletions,
            base_url: "https://example.test/v1".to_string(),
            auth_type: ProviderAuthType::Auto,
            api_key_env_var: "K".to_string(),
            api_key: None,
            model: "deepseek-free".to_string(),
            temperature: 0.2,
            max_output_tokens: 0,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            capabilities: crate::config::ProviderModelCapabilities::default(),
            thinking_param_pattern: ThinkingParamPattern::None,
        }
    }

    #[test]
    fn openai_body_omits_max_tokens_when_zero_sentinel() {
        let config = test_selection();
        let omitted = with_openai_request_options(
            json!({"model": "m", "messages": [], "max_tokens": 0}),
            &config,
        );
        assert!(
            omitted.get("max_tokens").is_none(),
            "0 哨兵必须从请求体省略 max_tokens（由上游决定输出上限）: {omitted}"
        );
        let kept = with_openai_request_options(
            json!({"model": "m", "messages": [], "max_tokens": 1024}),
            &config,
        );
        assert_eq!(kept["max_tokens"], 1024, "非零上限保持原样下发");
    }

    #[test]
    fn anthropic_body_falls_back_when_zero_sentinel() {
        let config = test_selection();
        let body = with_anthropic_request_options(
            json!({"model": "m", "messages": [], "max_tokens": 0}),
            &config,
        );
        assert_eq!(
            body["max_tokens"], 128_000,
            "Anthropic Messages 协议强制要求 max_tokens，0 哨兵取兜底值"
        );
    }

    #[test]
    fn anthropic_tool_result_includes_image_block_only_when_vision_enabled() {
        use pony_protocol::tool_types::ToolResultImage;

        let result = ToolResult {
            tool_name: "view_image".to_string(),
            status: "ok".to_string(),
            output: "Loaded screen.png".to_string(),
            duration_ms: 10,
            images: vec![ToolResultImage {
                mime_type: "image/png".to_string(),
                data_url: "data:image/png;base64,iVBORw0KGgo=".to_string(),
                path: Some("screen.png".to_string()),
            }],
        };

        let vision_content = anthropic_tool_result_content_with_vision(&result, true);
        let blocks = vision_content.as_array().expect("content must be array");
        assert!(blocks
            .iter()
            .any(|b| b.get("type").and_then(Value::as_str) == Some("text")));
        let img = blocks
            .iter()
            .find(|b| b.get("type").and_then(Value::as_str) == Some("image"))
            .expect("image block must be included when supports_image_input == true");
        assert_eq!(img["source"]["type"], "base64");
        assert_eq!(img["source"]["media_type"], "image/png");
        assert_eq!(img["source"]["data"], "iVBORw0KGgo=");

        let non_vision_content = anthropic_tool_result_content_with_vision(&result, false);
        let nv_blocks = non_vision_content.as_array().expect("content must be array");
        assert!(!nv_blocks
            .iter()
            .any(|b| b.get("type").and_then(Value::as_str) == Some("image")));
    }

    #[test]
    fn openai_tool_result_never_injects_images_into_assistant_and_strips_when_non_vision() {
        use pony_protocol::tool_types::ToolResultImage;

        let call = ToolCall {
            call_id: Some("call_img_1".to_string()),
            name: "view_image".to_string(),
            arguments: json!({ "path": "screen.png" }),
            plan: None,
        };
        let result = ToolResult {
            tool_name: "view_image".to_string(),
            status: "ok".to_string(),
            output: "Loaded screen.png".to_string(),
            duration_ms: 10,
            images: vec![ToolResultImage {
                mime_type: "image/png".to_string(),
                data_url: "data:image/png;base64,iVBORw0KGgo=".to_string(),
                path: Some("screen.png".to_string()),
            }],
        };

        let vision_msgs = provider_native_tool_results_messages_for_protocol_with_vision(
            &ProviderProtocol::OpenAiCompletions,
            &[(&call, &result)],
            true,
        );
        assert!(
            vision_msgs
                .iter()
                .any(|m| m.get("role").and_then(Value::as_str) == Some("user")
                    && m.to_string().contains("iVBORw0KGgo=")),
            "vision-enabled OpenAI tool result should append companion user image message"
        );
        for msg in &vision_msgs {
            assert_ne!(msg.get("role").and_then(Value::as_str), Some("assistant"));
        }

        let non_vision_msgs = provider_native_tool_results_messages_for_protocol_with_vision(
            &ProviderProtocol::OpenAiCompletions,
            &[(&call, &result)],
            false,
        );
        for msg in &non_vision_msgs {
            let serialized = msg.to_string();
            assert!(!serialized.contains("image_url"));
            assert!(!serialized.contains("iVBORw0KGgo="));
        }
    }

    #[test]
    fn openai_messages_with_tool_results_gates_images_on_vision_capability() {
        use pony_protocol::tool_types::ToolResultImage;

        let base = vec![json!({ "role": "user", "content": "inspect image" })];
        let call = ToolCall {
            call_id: Some("call_v1".to_string()),
            name: "view_image".to_string(),
            arguments: json!({ "path": "shot.png" }),
            plan: None,
        };
        let assistant = json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_v1",
                "type": "function",
                "function": { "name": "view_image", "arguments": "{\"path\":\"shot.png\"}" }
            }]
        });
        let result = ToolResult {
            tool_name: "view_image".to_string(),
            status: "ok".to_string(),
            output: "ok".to_string(),
            duration_ms: 1,
            images: vec![ToolResultImage {
                mime_type: "image/png".to_string(),
                data_url: "data:image/png;base64,iVBORw0KGgo=".to_string(),
                path: Some("shot.png".to_string()),
            }],
        };

        let on = openai_messages_with_tool_results_with_vision(
            &base, &assistant, &[call.clone()], &[result.clone()], true,
        )
        .expect("vision batch messages");
        assert!(on.iter().any(|m| m["role"] == "user" && m.to_string().contains("image_url")));

        let off = openai_messages_with_tool_results(&base, &assistant, &[call], &[result])
            .expect("fail-closed batch messages");
        assert!(!off.iter().any(|m| m.to_string().contains("image_url")));
    }

    #[test]
    fn anthropic_messages_with_tool_results_gates_images_on_vision_capability() {
        let base = vec![json!({"role": "user", "content": "check"})];
        let assistant = json!({
            "role": "assistant",
            "content": [{"type": "tool_use", "id": "tu_1", "name": "view_image", "input": {"path": "shot.png"}}]
        });
        let call = ToolCall {
            name: "view_image".to_string(),
            arguments: json!({"path": "shot.png"}),
            call_id: Some("tu_1".to_string()),
            plan: None,
        };
        let result = ToolResult {
            tool_name: "view_image".to_string(),
            status: "ok".to_string(),
            output: "ok".to_string(),
            duration_ms: 1,
            images: vec![pony_protocol::tool_types::ToolResultImage {
                mime_type: "image/png".to_string(),
                data_url: "data:image/png;base64,iVBORw0KGgo=".to_string(),
                path: Some("shot.png".to_string()),
            }],
        };

        let on = anthropic_messages_with_tool_results_with_vision(
            &base, &assistant, &[call.clone()], &[result.clone()], true,
        )
        .expect("vision anthropic batch messages");
        assert!(serde_json::to_string(&on).expect("json").contains("\"type\":\"image\""));

        let off = anthropic_messages_with_tool_results(&base, &assistant, &[call], &[result])
            .expect("fail-closed anthropic batch messages");
        assert!(!serde_json::to_string(&off).expect("json").contains("\"type\":\"image\""));
    }
}
