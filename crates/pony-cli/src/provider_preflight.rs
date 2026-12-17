//! CLI 启动前 API Key 预检与交互式 Provider / Model 选择器。
//!
//! 当 `ponycli` 在 `text` 模式下解析出的目标 provider 缺少 API Key 时：
//! - 交互终端且存在已配置密钥的其他 provider ⇒ 弹出简洁的 provider / model 选择菜单，选完直接继续执行；
//! - 非交互终端或全部 provider 均未配置密钥 ⇒ 立即给出清晰可操作提示并退出，不加载/写盘脏会话、不进入 runtime 空转。

use pony_agent_core::agent::config::{
    ProviderConfigView, ProviderModelConfig, ProviderRegistryView, ResolvedProviderSelection,
};
use std::io::{BufRead, Write};

const MAX_PROMPT_ATTEMPTS: usize = 3;

/// 用户在交互菜单中确认的 provider / model 选择。
///
/// `model` 承载注册表条目的 `model.id`（而非上游 `model.model` 名），
/// 保证同一 provider 下存在同名多变体配置时按 `id` 精确命中。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderChoice {
    pub provider_id: String,
    pub model: Option<String>,
}

/// 判断已解析的选路结果是否具备非空 API Key。
#[must_use]
pub fn has_api_key(selection: &ResolvedProviderSelection) -> bool {
    selection
        .api_key
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty())
}

/// 将命令行传入的 `--provider <value>` 解析为注册表中的规范 `provider.id`。
///
/// 匹配优先级（均按无歧义原则 fail-closed）：
/// 1. 精确匹配 `provider.id`；
/// 2. 忽略大小写匹配 `provider.id`；
/// 3. 忽略大小写匹配去掉 `provider-` 前缀后的短名（如 `openai` -> `provider-openai`）；
/// 4. 忽略大小写匹配 `provider.name`（若存在同名多条记录则报错并列出候选 `id`）。
pub fn resolve_provider_alias(view: &ProviderRegistryView, input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("`--provider` 不能为空".to_string());
    }

    if let Some(exact) = view.providers.iter().find(|provider| provider.id == trimmed) {
        return Ok(exact.id.clone());
    }

    let ci_id_matches: Vec<&ProviderConfigView> = view
        .providers
        .iter()
        .filter(|provider| provider.id.eq_ignore_ascii_case(trimmed))
        .collect();
    if ci_id_matches.len() == 1 {
        return Ok(ci_id_matches[0].id.clone());
    }

    let prefixed = format!("provider-{trimmed}");
    let prefix_matches: Vec<&ProviderConfigView> = view
        .providers
        .iter()
        .filter(|provider| provider.id.eq_ignore_ascii_case(&prefixed))
        .collect();
    if prefix_matches.len() == 1 {
        return Ok(prefix_matches[0].id.clone());
    }

    let name_matches: Vec<&ProviderConfigView> = view
        .providers
        .iter()
        .filter(|provider| provider.name.trim().eq_ignore_ascii_case(trimmed))
        .collect();
    if name_matches.len() == 1 {
        return Ok(name_matches[0].id.clone());
    }
    if name_matches.len() > 1 {
        let ids = name_matches
            .iter()
            .map(|provider| provider.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "provider 名称 '{trimmed}' 存在多个匹配项，请使用精确 id：{ids}"
        ));
    }

    if view.providers.is_empty() {
        return Err(format!(
            "未知 provider '{trimmed}'：当前注册表（providers.json）中无已配置 provider"
        ));
    }

    let available = view
        .providers
        .iter()
        .map(|provider| {
            let short = provider
                .id
                .strip_prefix("provider-")
                .unwrap_or(&provider.id);
            if short == provider.id {
                provider.id.clone()
            } else {
                format!("{short} ({})", provider.id)
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "未知 provider '{trimmed}'；当前注册表可用 provider：{available}"
    ))
}

/// 返回注册表中所有已配置 API Key 的 provider（保持注册表顺序）。
#[must_use]
pub fn configured_providers(view: &ProviderRegistryView) -> Vec<&ProviderConfigView> {
    view.providers
        .iter()
        .filter(|provider| provider.api_key_present)
        .collect()
}

/// 格式化单个模型条目的可读展示名（当 `name` 与 `model` 不同时同时展示以消除歧义）。
#[must_use]
pub fn format_model_label(model: &ProviderModelConfig) -> String {
    if model.name.trim().is_empty() || model.name == model.model {
        model.model.clone()
    } else {
        format!("{} ({})", model.name, model.model)
    }
}

/// 解析某个 provider 的默认模型展示名。
#[must_use]
pub fn default_model_label(provider: &ProviderConfigView) -> String {
    provider
        .selected_model_id
        .as_deref()
        .and_then(|selected| provider.models.iter().find(|model| model.id == selected))
        .or_else(|| provider.models.first())
        .map_or_else(|| "(default)".to_string(), format_model_label)
}

/// 构造显式 `--gateway` 缺少 `--api-key` 时的简洁错误提示（避免交互默认回车误切云端 provider）。
#[must_use]
pub fn format_gateway_missing_key_message(gateway_url: &str, model: &str) -> String {
    format!(
        "自定义 gateway `{gateway_url}`（模型 `{model}`）缺少 API Key。\n请通过 `--api-key <key>` 或环境变量 `PONY_API_KEY` 传入密钥后重试。"
    )
}

/// 构造非交互场景（或无任何已配密钥 provider 时）的简洁错误提示。
#[must_use]
pub fn format_missing_key_message(
    selection: &ResolvedProviderSelection,
    configured: &[&ProviderConfigView],
) -> String {
    format_missing_key_message_with_program(
        selection,
        configured,
        crate::program_name::LEGACY_PROGRAM_NAME,
    )
}

/// 同 [`format_missing_key_message`]，但用户可见程序名按入口渲染（契约 C4）。
#[must_use]
pub fn format_missing_key_message_with_program(
    selection: &ResolvedProviderSelection,
    configured: &[&ProviderConfigView],
    program_name: &str,
) -> String {
    let mut lines = vec![format!(
        "provider `{}`（模型 `{}`）缺少 API Key（环境变量：`{}`）。",
        selection.requested_name, selection.model, selection.api_key_env_var
    )];

    if configured.is_empty() {
        lines.push(format!(
            "请先设置环境变量 `export {}=<your-key>`，或通过 `--api-key <key>` 传入，或在桌面端/TUI 模型配置页保存密钥。",
            selection.api_key_env_var
        ));
    } else {
        let available = configured
            .iter()
            .map(|provider| format!("{} ({})", provider.name, provider.id))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("已配置密钥的可用 provider：{available}"));
        if let Some(first) = configured.first() {
            lines.push(format!(
                "可指定通道重试：{prog} --provider {} -p \"...\"",
                first.id,
                prog = crate::program_name::program_label(program_name)
            ));
        }
    }

    lines.join("\n")
}

/// 交互菜单的颜色输出模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptColor {
    Plain,
    Ansi,
}

/// 在交互终端中弹出面向用户阅读友好的 provider（以及多模型时的 model）选择菜单（纯文本默认样式）。
///
/// 返回 `Ok(Some(choice))` 表示用户选中并可继续执行；
/// 返回 `Ok(None)` 表示用户取消、EOF 或连续无效输入。
pub fn prompt_provider_and_model<R: BufRead, W: Write>(
    selection: &ResolvedProviderSelection,
    configured: &[&ProviderConfigView],
    reader: &mut R,
    writer: &mut W,
) -> Result<Option<ProviderChoice>, String> {
    prompt_provider_and_model_styled(selection, configured, reader, writer, PromptColor::Plain)
}

/// 在交互终端中弹出 provider / model 选择菜单，支持纯文本或轻量 ANSI 高亮。
pub fn prompt_provider_and_model_styled<R: BufRead, W: Write>(
    selection: &ResolvedProviderSelection,
    configured: &[&ProviderConfigView],
    reader: &mut R,
    writer: &mut W,
    color: PromptColor,
) -> Result<Option<ProviderChoice>, String> {
    if configured.is_empty() {
        return Ok(None);
    }

    let (warn, bold, cyan, dim, green, reset) = match color {
        PromptColor::Ansi => (
            "\x1b[33m",
            "\x1b[1m",
            "\x1b[36m",
            "\x1b[2m",
            "\x1b[32m",
            "\x1b[0m",
        ),
        PromptColor::Plain => ("", "", "", "", "", ""),
    };

    writeln!(
        writer,
        "{warn}⚠{reset} 默认通道 {bold}{}{reset}（{}）未配置 API Key，请选择可用通道继续：\n",
        selection.requested_name, selection.model
    )
    .map_err(|err| format!("写入交互提示失败：{err}"))?;

    let name_width = configured
        .iter()
        .map(|provider| provider.name.chars().count())
        .max()
        .unwrap_or(10)
        .clamp(10, 22);

    for (index, provider) in configured.iter().enumerate() {
        let model_label = default_model_label(provider);
        let pad = name_width.saturating_sub(provider.name.chars().count());
        let spacer = " ".repeat(pad + 2);
        writeln!(
            writer,
            "  {cyan}{}){reset} {bold}{}{reset}{spacer}{dim}{}{reset}",
            index + 1,
            provider.name,
            model_label
        )
        .map_err(|err| format!("写入交互提示失败：{err}"))?;
    }
    writeln!(writer).map_err(|err| format!("写入交互提示失败：{err}"))?;

    let provider_prompt = if configured.len() == 1 {
        "选择 [1]（回车确认，q 取消）: ".to_string()
    } else {
        format!("选择 [1-{}]（回车默认 1，q 取消）: ", configured.len())
    };
    let Some(provider_idx) = read_menu_index(reader, writer, &provider_prompt, configured.len(), 0)?
    else {
        return Ok(None);
    };

    let chosen_provider = configured[provider_idx];
    let (chosen_model, chosen_model_display) = if chosen_provider.models.len() > 1 {
        let default_idx = chosen_provider
            .selected_model_id
            .as_deref()
            .and_then(|selected| {
                chosen_provider
                    .models
                    .iter()
                    .position(|model| model.id == selected)
            })
            .unwrap_or(0);
        writeln!(writer, "\n选择 {bold}{}{reset} 的模型：\n", chosen_provider.name)
            .map_err(|err| format!("写入交互提示失败：{err}"))?;
        for (index, model) in chosen_provider.models.iter().enumerate() {
            let suffix = if index == default_idx {
                format!(" {dim}(默认){reset}")
            } else {
                String::new()
            };
            writeln!(
                writer,
                "  {cyan}{}){reset} {}{}",
                index + 1,
                format_model_label(model),
                suffix
            )
            .map_err(|err| format!("写入交互提示失败：{err}"))?;
        }
        writeln!(writer).map_err(|err| format!("写入交互提示失败：{err}"))?;
        let Some(model_idx) = read_menu_index(
            reader,
            writer,
            &format!(
                "选择 [1-{}]（回车默认 {}，q 取消）: ",
                chosen_provider.models.len(),
                default_idx + 1
            ),
            chosen_provider.models.len(),
            default_idx,
        )?
        else {
            return Ok(None);
        };
        let display = chosen_provider
            .models
            .get(model_idx)
            .map_or_else(|| default_model_label(chosen_provider), format_model_label);
        let id = if model_idx == default_idx {
            None
        } else {
            chosen_provider
                .models
                .get(model_idx)
                .map(|model| model.id.clone())
        };
        (id, display)
    } else {
        (None, default_model_label(chosen_provider))
    };

    writeln!(
        writer,
        "{green}✓{reset} 已切换至 {bold}{}{reset} · {}\n",
        chosen_provider.name, chosen_model_display
    )
    .map_err(|err| format!("写入交互提示失败：{err}"))?;

    Ok(Some(ProviderChoice {
        provider_id: chosen_provider.id.clone(),
        model: chosen_model,
    }))
}

fn read_menu_index<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    prompt: &str,
    len: usize,
    default_idx: usize,
) -> Result<Option<usize>, String> {
    for attempt in 0..MAX_PROMPT_ATTEMPTS {
        write!(writer, "{prompt}").map_err(|err| format!("写入交互提示失败：{err}"))?;
        writer
            .flush()
            .map_err(|err| format!("刷新交互提示失败：{err}"))?;

        let mut line = String::new();
        let bytes = reader
            .read_line(&mut line)
            .map_err(|err| format!("读取用户输入失败：{err}"))?;
        if bytes == 0 {
            let _ = writeln!(writer);
            return Ok(None);
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(Some(default_idx));
        }
        if trimmed.eq_ignore_ascii_case("q") || trimmed.eq_ignore_ascii_case("quit") {
            return Ok(None);
        }
        if let Ok(number) = trimmed.parse::<usize>() {
            if (1..=len).contains(&number) {
                return Ok(Some(number - 1));
            }
        }
        // 不回显原始输入，避免用户误把 API Key 贴进菜单时泄露到 stderr/录屏日志。
        if attempt + 1 < MAX_PROMPT_ATTEMPTS {
            writeln!(writer, "无效输入，请输入 1-{len} 或 q 取消。")
                .map_err(|err| format!("写入交互提示失败：{err}"))?;
        } else {
            writeln!(writer, "无效输入次数过多，已取消。")
                .map_err(|err| format!("写入交互提示失败：{err}"))?;
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pony_agent_core::agent::config::{
        ProviderCapabilityPreset, ProviderModelCapabilities, ProviderModelConfig,
        ThinkingParamPattern,
    };
    use pony_protocol::provider_types::{ProviderAuthType, ProviderProtocol};
    use std::io::Cursor;

    fn sample_selection(api_key: Option<&str>) -> ResolvedProviderSelection {
        ResolvedProviderSelection {
            requested_name: "openai".to_string(),
            provider_name: "openai".to_string(),
            protocol: ProviderProtocol::OpenAiCompletions,
            base_url: "https://api.openai.com/v1".to_string(),
            auth_type: ProviderAuthType::Auto,
            api_key_env_var: "OPENAI_API_KEY".to_string(),
            api_key: api_key.map(str::to_string),
            model: "gpt-4.1-mini".to_string(),
            temperature: 0.2,
            max_output_tokens: 4096,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            capabilities: ProviderModelCapabilities::default(),
            thinking_param_pattern: ThinkingParamPattern::None,
        }
    }

    fn sample_model(id: &str, name: &str, model: &str) -> ProviderModelConfig {
        ProviderModelConfig {
            id: id.to_string(),
            name: name.to_string(),
            model: model.to_string(),
            temperature: 0.2,
            max_output_tokens: 4096,
            capability_preset: ProviderCapabilityPreset::OpenAiChat,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            protocol: Some(ProviderProtocol::OpenAiCompletions),
            base_url: None,
            tier: None,
            note: None,
            alias: None,
            capabilities: ProviderModelCapabilities::default(),
        }
    }

    fn sample_provider(
        id: &str,
        name: &str,
        api_key_present: bool,
        models: Vec<ProviderModelConfig>,
    ) -> ProviderConfigView {
        let selected_model_id = models.first().map(|m| m.id.clone());
        ProviderConfigView {
            id: id.to_string(),
            name: name.to_string(),
            protocol: ProviderProtocol::OpenAiCompletions,
            base_url: "https://example.com/v1".to_string(),
            auth_type: ProviderAuthType::Auto,
            api_key_env_var: "TEST_API_KEY".to_string(),
            api_key_value: String::new(),
            api_key_present,
            supported_protocols: vec![],
            endpoints: vec![],
            selected_model_id,
            models,
        }
    }

    #[test]
    fn has_api_key_rejects_none_and_whitespace() {
        assert!(!has_api_key(&sample_selection(None)));
        assert!(!has_api_key(&sample_selection(Some("   "))));
        assert!(has_api_key(&sample_selection(Some("fake-test-key"))));
    }

    #[test]
    fn configured_providers_filters_only_present_keys() {
        let view = ProviderRegistryView {
            upstream_policy: Default::default(),
            selected_provider_id: Some("provider-openai".to_string()),
            failover_provider_ids: vec![],
            preferred_model_ids: vec![],
            delegation_pool: vec![],
            providers: vec![
                sample_provider("provider-openai", "OpenAI", false, vec![]),
                sample_provider("provider-deepseek", "DeepSeek", true, vec![]),
                sample_provider("provider-anthropic", "Anthropic", true, vec![]),
            ],
        };
        let ids: Vec<&str> = configured_providers(&view)
            .into_iter()
            .map(|p| p.id.as_str())
            .collect();
        assert_eq!(ids, vec!["provider-deepseek", "provider-anthropic"]);
    }

    #[test]
    fn format_missing_key_message_lists_configured_and_empty_guidance() {
        let selection = sample_selection(None);
        let empty_msg = format_missing_key_message(&selection, &[]);
        assert!(empty_msg.contains("OPENAI_API_KEY"));
        assert!(empty_msg.contains("export OPENAI_API_KEY=<your-key>"));

        let deepseek = sample_provider(
            "provider-deepseek",
            "DeepSeek",
            true,
            vec![sample_model("m-chat", "deepseek-chat", "deepseek-chat")],
        );
        let msg = format_missing_key_message(&selection, &[&deepseek]);
        assert!(msg.contains("OPENAI_API_KEY"));
        assert!(msg.contains("provider-deepseek"));
        assert!(msg.contains("ponycli --provider provider-deepseek"));
    }

    #[test]
    fn prompt_selects_provider_and_returns_model_id_for_duplicate_model_names() {
        let selection = sample_selection(None);
        let deepseek = sample_provider(
            "provider-deepseek",
            "DeepSeek",
            true,
            vec![
                sample_model("m-chat-fast", "DeepSeek Fast", "deepseek-chat"),
                sample_model("m-chat-think", "DeepSeek Think", "deepseek-chat"),
            ],
        );
        let mut reader = Cursor::new(b"1\n2\n");
        let mut writer = Vec::new();
        let choice = prompt_provider_and_model(&selection, &[&deepseek], &mut reader, &mut writer)
            .expect("prompt ok");
        assert_eq!(
            choice,
            Some(ProviderChoice {
                provider_id: "provider-deepseek".to_string(),
                model: Some("m-chat-think".to_string()),
            })
        );
        let rendered = String::from_utf8(writer).unwrap();
        assert!(rendered.contains("DeepSeek Think (deepseek-chat)"));
        assert!(rendered.contains("选择 [1]（回车确认，q 取消）: "));
        assert!(rendered.contains("✓ 已切换至 DeepSeek · DeepSeek Think (deepseek-chat)"));
        assert!(!rendered.contains("provider-deepseek"));
    }

    #[test]
    fn prompt_empty_enter_uses_default_provider_and_default_model() {
        let selection = sample_selection(None);
        let deepseek = sample_provider(
            "provider-deepseek",
            "DeepSeek",
            true,
            vec![sample_model("m-chat", "deepseek-chat", "deepseek-chat")],
        );
        let mut reader = Cursor::new(b"\n");
        let mut writer = Vec::new();
        let choice = prompt_provider_and_model(&selection, &[&deepseek], &mut reader, &mut writer)
            .expect("prompt ok");
        assert_eq!(
            choice,
            Some(ProviderChoice {
                provider_id: "provider-deepseek".to_string(),
                model: None,
            })
        );
    }

    #[test]
    fn prompt_handles_cancel_eof_and_invalid_inputs_without_echoing_secret() {
        let selection = sample_selection(None);
        let deepseek = sample_provider(
            "provider-deepseek",
            "DeepSeek",
            true,
            vec![sample_model("m-chat", "deepseek-chat", "deepseek-chat")],
        );

        // Cancel with q
        let mut reader = Cursor::new(b"q\n");
        let mut writer = Vec::new();
        assert_eq!(
            prompt_provider_and_model(&selection, &[&deepseek], &mut reader, &mut writer).unwrap(),
            None
        );

        // EOF writes trailing newline
        let mut reader = Cursor::new(b"");
        let mut writer = Vec::new();
        assert_eq!(
            prompt_provider_and_model(&selection, &[&deepseek], &mut reader, &mut writer).unwrap(),
            None
        );
        assert!(String::from_utf8(writer).unwrap().ends_with('\n'));

        // Invalid input never echoes raw text (e.g. accidentally pasted key), then recovers
        let mut reader = Cursor::new(b"fakesecret-pasted-by-mistake\n1\n");
        let mut writer = Vec::new();
        let recovered =
            prompt_provider_and_model(&selection, &[&deepseek], &mut reader, &mut writer).unwrap();
        assert_eq!(
            recovered,
            Some(ProviderChoice {
                provider_id: "provider-deepseek".to_string(),
                model: None,
            })
        );
        let rendered = String::from_utf8(writer).unwrap();
        assert!(!rendered.contains("fakesecret-pasted-by-mistake"));

        // 3 consecutive invalid attempts cancel with clear message
        let mut reader = Cursor::new(b"99\n99\n99\n");
        let mut writer = Vec::new();
        assert_eq!(
            prompt_provider_and_model(&selection, &[&deepseek], &mut reader, &mut writer).unwrap(),
            None
        );
        assert!(String::from_utf8(writer)
            .unwrap()
            .contains("无效输入次数过多"));
    }

    #[test]
    fn resolve_provider_alias_supports_exact_short_prefix_and_name() {
        let view = ProviderRegistryView {
            upstream_policy: Default::default(),
            failover_provider_ids: vec![],
            preferred_model_ids: vec![],
            delegation_pool: vec![],
            selected_provider_id: Some("provider-openai".to_string()),
            providers: vec![
                sample_provider("provider-openai", "OpenAI", false, vec![]),
                sample_provider("provider-deepseek", "DeepSeek", true, vec![]),
                sample_provider("custom-gw", "My Gateway", true, vec![]),
            ],
        };

        assert_eq!(
            resolve_provider_alias(&view, "provider-openai").unwrap(),
            "provider-openai"
        );
        assert_eq!(
            resolve_provider_alias(&view, "openai").unwrap(),
            "provider-openai"
        );
        assert_eq!(
            resolve_provider_alias(&view, "DeepSeek").unwrap(),
            "provider-deepseek"
        );
        assert_eq!(
            resolve_provider_alias(&view, "my gateway").unwrap(),
            "custom-gw"
        );

        let err = resolve_provider_alias(&view, "nonexistent").unwrap_err();
        assert!(err.contains("openai (provider-openai)"));
        assert!(err.contains("deepseek (provider-deepseek)"));
        assert!(err.contains("custom-gw"));
    }

    #[test]
    fn resolve_provider_alias_rejects_ambiguous_name_fail_closed() {
        let view = ProviderRegistryView {
            upstream_policy: Default::default(),
            failover_provider_ids: vec![],
            preferred_model_ids: vec![],
            delegation_pool: vec![],
            selected_provider_id: None,
            providers: vec![
                sample_provider("provider-a", "Shared", true, vec![]),
                sample_provider("provider-b", "Shared", true, vec![]),
            ],
        };

        let err = resolve_provider_alias(&view, "shared").unwrap_err();
        assert!(err.contains("多个匹配项"));
        assert!(err.contains("provider-a"));
        assert!(err.contains("provider-b"));
    }
}
