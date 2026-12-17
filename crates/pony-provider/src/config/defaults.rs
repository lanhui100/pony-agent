//! 默认提供商与模型模板（从 config.rs 拆出以保持单文件规模在门禁上限内）。
use super::{
    DEFAULT_MAX_OUTPUT_TOKENS, DEFAULT_MODERN_MAX_OUTPUT_TOKENS, ProviderAuthType,
    ProviderCapabilityPreset, ProviderConfigStorage, ProviderModelConfig, ProviderProtocol,
    ProviderProtocolEndpoint, ProviderReasoningEffort, default_model_capabilities,
    default_protocol_endpoint, default_secret_ref,
};

pub(super) fn default_deepseek_v4_pro_model() -> ProviderModelConfig {
    ProviderModelConfig {
        id: "model-deepseek-v4-pro".to_string(),
        name: "DeepSeek V4 Pro".to_string(),
        model: "deepseek-v4-pro".to_string(),
        temperature: 0.2,
        max_output_tokens: DEFAULT_MODERN_MAX_OUTPUT_TOKENS,
        capability_preset: ProviderCapabilityPreset::DeepseekReasoner,
        reasoning_effort: Some(ProviderReasoningEffort::Medium),
        reasoning_budget_tokens: None,
        protocol: Some(ProviderProtocol::OpenAiCompletions),
        base_url: None,
        tier: None,
        note: None,
        alias: None,
        capabilities: default_model_capabilities(&ProviderProtocol::OpenAiCompletions, "deepseek-v4-pro"),
    }
}

pub(super) fn is_deepseek_v4_pro_model_value(model_name: &str) -> bool {
    let lower = model_name.trim().to_ascii_lowercase();
    lower == "deepseek-v4-pro" || lower.ends_with("/deepseek-v4-pro")
}

pub(super) fn model_uniqueness_key(model_name: &str) -> String {
    if is_deepseek_v4_pro_model_value(model_name) {
        "deepseek-v4-pro".to_string()
    } else {
        model_name.trim().to_ascii_lowercase()
    }
}

fn default_ppx_provider_template() -> ProviderConfigStorage {
    ProviderConfigStorage {
        id: "provider-ppx".to_string(),
        name: "ppx".to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url: "https://api.psydo.top/v1".to_string(),
        auth_type: ProviderAuthType::Auto,
        api_key_env_var: "PPX_API_KEY".to_string(),
        secret_ref: default_secret_ref("provider-ppx"),
        api_key_value: String::new(),
        selected_model_id: Some("model-ppx-default".to_string()),
        models: vec![ProviderModelConfig {
            id: "model-ppx-default".to_string(),
            name: "GPT 5.4".to_string(),
            model: "gpt-5.4".to_string(),
            temperature: 0.2,
            max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
            capability_preset: ProviderCapabilityPreset::OpenAiReasoning,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            protocol: Some(ProviderProtocol::OpenAiCompletions),
            base_url: None,
            tier: None,
            note: None,
            alias: None,
            capabilities: default_model_capabilities(&ProviderProtocol::OpenAiCompletions, "gpt-5.4"),
        }],
        supported_protocols: vec![ProviderProtocol::OpenAiCompletions],
        endpoints: vec![
            ProviderProtocolEndpoint {
                protocol: ProviderProtocol::OpenAiCompletions,
                enabled: true,
                base_url: "https://api.psydo.top/v1".to_string(),
                auth_type: ProviderAuthType::Auto,
            },
            default_protocol_endpoint(&ProviderProtocol::AnthropicMessages),
        ],
    }
}

pub(super) fn default_provider_templates() -> Vec<ProviderConfigStorage> {
    vec![
        default_ppx_provider_template(),
        ProviderConfigStorage {
            id: "provider-openai".to_string(),
            name: "openai".to_string(),
            protocol: ProviderProtocol::OpenAiCompletions,
            base_url: "https://api.openai.com/v1".to_string(),
            auth_type: ProviderAuthType::Auto,
            api_key_env_var: "OPENAI_API_KEY".to_string(),
            secret_ref: default_secret_ref("provider-openai"),
            api_key_value: String::new(),
            selected_model_id: Some("model-openai-default".to_string()),
            models: vec![ProviderModelConfig {
                id: "model-openai-default".to_string(),
                name: "GPT 4.1 Mini".to_string(),
                model: "gpt-4.1-mini".to_string(),
                temperature: 0.2,
                max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
                capability_preset: ProviderCapabilityPreset::OpenAiChat,
                reasoning_effort: None,
                reasoning_budget_tokens: None,
                protocol: Some(ProviderProtocol::OpenAiCompletions),
                base_url: None,
                tier: None,
                note: None,
                alias: None,
                capabilities: default_model_capabilities(&ProviderProtocol::OpenAiCompletions, "gpt-4.1-mini"),
            }],
            supported_protocols: vec![ProviderProtocol::OpenAiCompletions],
            endpoints: vec![
                ProviderProtocolEndpoint {
                    protocol: ProviderProtocol::OpenAiCompletions,
                    enabled: true,
                    base_url: "https://api.openai.com/v1".to_string(),
                    auth_type: ProviderAuthType::Auto,
                },
                default_protocol_endpoint(&ProviderProtocol::AnthropicMessages),
            ],
        },
        ProviderConfigStorage {
            id: "provider-openrouter".to_string(),
            name: "openrouter".to_string(),
            protocol: ProviderProtocol::OpenAiCompletions,
            base_url: "https://openrouter.ai/api/v1".to_string(),
            auth_type: ProviderAuthType::Auto,
            api_key_env_var: "OPENROUTER_API_KEY".to_string(),
            secret_ref: default_secret_ref("provider-openrouter"),
            api_key_value: String::new(),
            selected_model_id: Some("model-openrouter-default".to_string()),
            models: vec![ProviderModelConfig {
                id: "model-openrouter-default".to_string(),
                name: "OpenAI GPT-4.1 Mini".to_string(),
                model: "openai/gpt-4.1-mini".to_string(),
                temperature: 0.2,
                max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
                capability_preset: ProviderCapabilityPreset::OpenAiChat,
                reasoning_effort: None,
                reasoning_budget_tokens: None,
                protocol: Some(ProviderProtocol::OpenAiCompletions),
                base_url: None,
                tier: None,
                note: None,
                alias: None,
                capabilities: default_model_capabilities(
                    &ProviderProtocol::OpenAiCompletions,
                    "openai/gpt-4.1-mini",
                ),
            }],
            supported_protocols: vec![ProviderProtocol::OpenAiCompletions],
            endpoints: vec![
                ProviderProtocolEndpoint {
                    protocol: ProviderProtocol::OpenAiCompletions,
                    enabled: true,
                    base_url: "https://openrouter.ai/api/v1".to_string(),
                    auth_type: ProviderAuthType::Auto,
                },
                default_protocol_endpoint(&ProviderProtocol::AnthropicMessages),
            ],
        },
        ProviderConfigStorage {
            id: "provider-deepseek".to_string(),
            name: "deepseek".to_string(),
            protocol: ProviderProtocol::OpenAiCompletions,
            base_url: "https://api.deepseek.com/v1".to_string(),
            auth_type: ProviderAuthType::Auto,
            api_key_env_var: "DEEPSEEK_API_KEY".to_string(),
            secret_ref: default_secret_ref("provider-deepseek"),
            api_key_value: String::new(),
            selected_model_id: Some("model-deepseek-default".to_string()),
            models: vec![
                ProviderModelConfig {
                    id: "model-deepseek-default".to_string(),
                    name: "DeepSeek V4 Flash".to_string(),
                    model: "deepseek-v4-flash".to_string(),
                    temperature: 0.2,
                    max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
                    capability_preset: ProviderCapabilityPreset::DeepseekChat,
                    reasoning_effort: None,
                    reasoning_budget_tokens: None,
                    protocol: Some(ProviderProtocol::OpenAiCompletions),
                    base_url: None,
                    tier: None,
                    note: None,
                    alias: None,
                    capabilities: default_model_capabilities(
                        &ProviderProtocol::OpenAiCompletions,
                        "deepseek-v4-flash",
                    ),
                },
                default_deepseek_v4_pro_model(),
            ],
            supported_protocols: vec![ProviderProtocol::OpenAiCompletions],
            endpoints: vec![
                ProviderProtocolEndpoint {
                    protocol: ProviderProtocol::OpenAiCompletions,
                    enabled: true,
                    base_url: "https://api.deepseek.com/v1".to_string(),
                    auth_type: ProviderAuthType::Auto,
                },
                default_protocol_endpoint(&ProviderProtocol::AnthropicMessages),
            ],
        },
        ProviderConfigStorage {
            id: "provider-anthropic".to_string(),
            name: "anthropic".to_string(),
            protocol: ProviderProtocol::AnthropicMessages,
            base_url: "https://api.anthropic.com/v1".to_string(),
            auth_type: ProviderAuthType::Auto,
            api_key_env_var: "ANTHROPIC_API_KEY".to_string(),
            secret_ref: default_secret_ref("provider-anthropic"),
            api_key_value: String::new(),
            selected_model_id: Some("model-anthropic-default".to_string()),
            models: vec![ProviderModelConfig {
                id: "model-anthropic-default".to_string(),
                name: "Claude Sonnet".to_string(),
                model: "claude-3-7-sonnet-latest".to_string(),
                temperature: 0.2,
                max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
                capability_preset: ProviderCapabilityPreset::AnthropicThinking,
                reasoning_effort: None,
                reasoning_budget_tokens: None,
                protocol: Some(ProviderProtocol::AnthropicMessages),
                base_url: None,
                tier: None,
                note: None,
                alias: None,
                capabilities: default_model_capabilities(
                    &ProviderProtocol::AnthropicMessages,
                    "claude-3-7-sonnet-latest",
                ),
            }],
            supported_protocols: vec![ProviderProtocol::AnthropicMessages],
            endpoints: vec![
                default_protocol_endpoint(&ProviderProtocol::OpenAiCompletions),
                ProviderProtocolEndpoint {
                    protocol: ProviderProtocol::AnthropicMessages,
                    enabled: true,
                    base_url: "https://api.anthropic.com/v1".to_string(),
                    auth_type: ProviderAuthType::Auto,
                },
            ],
        },
    ]
}
