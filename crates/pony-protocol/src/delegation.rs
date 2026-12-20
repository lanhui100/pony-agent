//! 模型分层（两级角色定位）、能力标签与简短备注协议定义，供模型注册、智选（Smart Route）与工具契约共用。
//!
//! - [`ModelTier`]：面向多 Agent 编排的两级算力定位：`workhorse`（主力）、`flagship`（旗舰）；
//!   向后兼容历史三级序列化别名（`light`/`standard` → `workhorse`，`advanced` → `flagship`）。
//! - [`infer_model_tier`]：按常见模型名规则提供预设等级推断（声明值优先，未声明时作为补缺）。
//! - [`normalize_model_note`]：规范化用户填写的模型简短备注（单行、去首尾空白、上限 60 字符）。
//! - [`ModelCapabilityTag`]：面向多模态与推理演进的可扩展能力标签（含图像/视频/音频输入输出、推理、工具调用），
//!   便于后续按提供商自动采集参数（如 Google / OpenAI 音视频多模态模型）时零破坏接入。

use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;

/// 模型简短备注的最大字符数（按 Unicode 标量值计数，中文/英文一致）。
pub const MODEL_NOTE_MAX_CHARS: usize = 60;

/// 模型别名的最大字符数（按 Unicode 标量值计数，中文/英文一致）。
pub const MODEL_ALIAS_MAX_CHARS: usize = 32;

/// 模型算力定位等级（面向多 Agent 编排的两级划分）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelTier {
    /// 主力级（高频默认）：常规编码、测试、重构、探索检索、摘要与并行队友执行。
    #[serde(alias = "light", alias = "standard")]
    Workhorse,
    /// 旗舰级（稀缺升级）：顶层架构规划、复杂任务编排、深度评审与疑难问题诊断。
    #[serde(alias = "advanced")]
    Flagship,
}

impl ModelTier {
    pub const ALL: [ModelTier; 2] = [ModelTier::Workhorse, ModelTier::Flagship];

    pub fn as_str(self) -> &'static str {
        match self {
            ModelTier::Workhorse => "workhorse",
            ModelTier::Flagship => "flagship",
        }
    }

    pub fn display_label_zh(self) -> &'static str {
        match self {
            ModelTier::Workhorse => "主力",
            ModelTier::Flagship => "旗舰",
        }
    }

    /// 宽松解析（忽略大小写与首尾空白，兼容历史别名 `light`/`standard`→`workhorse`、`advanced`→`flagship`），非法值返回明确错误。
    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "workhorse" | "light" | "standard" => Ok(ModelTier::Workhorse),
            "flagship" | "advanced" => Ok(ModelTier::Flagship),
            other => Err(format!(
                "无效的模型等级 '{other}'，仅支持 workhorse | flagship"
            )),
        }
    }
}

impl fmt::Display for ModelTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 宽容反序列化可选 `ModelTier`：未知值或非法类型一律降级为 `None`，
/// 与前端 `normalizeModelTier` 保持一致，避免手改 `providers.json` 导致整份配置加载失败。
pub fn deserialize_option_model_tier_lenient<'de, D>(
    deserializer: D,
) -> Result<Option<ModelTier>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(raw) = value.as_ref().and_then(serde_json::Value::as_str) else {
        return Ok(None);
    };
    Ok(ModelTier::parse_str(raw).ok())
}

/// 判断字符是否属于需要剥离的不可见 Unicode 格式/双向控制字符（Cf 等）。
///
/// 显式枚举区间以与前端 `normalizeModelNote` 保持跨语言 1:1 一致：
/// U+00AD、U+061C、U+180E、U+200B..=U+200F、U+202A..=U+202E、
/// U+2060..=U+2064、U+2066..=U+206F、U+FEFF、U+FFF9..=U+FFFB。
fn is_stripped_note_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
    )
}

/// 规整模型简短备注：剔除非空白控制字符（Cc）与不可见格式/双向控制字符（Cf 等，见
/// [`is_stripped_note_format_char`]）、合并所有空白（含 U+0085 NEL）为单空格、去首尾空白、
/// 截断至 [`MODEL_NOTE_MAX_CHARS`] 个 Unicode 码点并修剪尾随空白。
///
/// 空串或纯空白/格式符返回 `None`。
fn normalize_single_line_text(raw: &str, max_chars: usize) -> Option<String> {
    let sanitized: String = raw
        .chars()
        .filter(|c| (!c.is_control() || c.is_whitespace()) && !is_stripped_note_format_char(*c))
        .collect();
    let collapsed = sanitized.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let truncated: String = collapsed.chars().take(max_chars).collect();
    let trimmed = truncated.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[must_use]
pub fn normalize_model_note(raw: &str) -> Option<String> {
    normalize_single_line_text(raw, MODEL_NOTE_MAX_CHARS)
}

/// 规整模型别名：剔除控制字符与不可见格式符、合并空白为单空格、去首尾空白、
/// 截断至 [`MODEL_ALIAS_MAX_CHARS`] 个 Unicode 码点并修剪尾随空白。
///
/// 空串或纯空白/格式符返回 `None`。
#[must_use]
pub fn normalize_model_alias(raw: &str) -> Option<String> {
    normalize_single_line_text(raw, MODEL_ALIAS_MAX_CHARS)
}

/// 判断点分词 token 是否形如 `<num>b`（`^\d+(\.\d+)?b$`）且参数规模 `0 < value <= 8.0`。
fn is_small_param_token(token: &str) -> bool {
    let Some(num) = token.strip_suffix('b') else {
        return false;
    };
    let mut parts = num.split('.');
    let Some(int_part) = parts.next() else {
        return false;
    };
    if int_part.is_empty() || !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if let Some(frac_part) = parts.next() {
        if frac_part.is_empty() || !frac_part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    if parts.next().is_some() {
        return false;
    }
    num.parse::<f64>()
        .ok()
        .is_some_and(|v| v.is_finite() && v > 0.0 && v <= 8.0)
}

/// 宽容反序列化可选模型简短备注：非字符串或纯空白一律降级为 `None`，超长自动截断至 60 字符。
///
/// # Errors
///
/// 仅当底层 `Deserializer` 本身反序列化 JSON 值失败时返回错误。
pub fn deserialize_option_model_note_lenient<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(raw) = value.as_ref().and_then(serde_json::Value::as_str) else {
        return Ok(None);
    };
    Ok(normalize_model_note(raw))
}

/// 宽容反序列化可选模型别名：非字符串或纯空白一律降级为 `None`，超长自动截断至 32 字符。
///
/// # Errors
///
/// 仅当底层 `Deserializer` 本身反序列化 JSON 值失败时返回错误。
pub fn deserialize_option_model_alias_lenient<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(raw) = value.as_ref().and_then(serde_json::Value::as_str) else {
        return Ok(None);
    };
    Ok(normalize_model_alias(raw))
}

/// 基于常见模型命名规则的预设等级推断（仅用于未显式声明 `tier` 时的默认补缺）。
///
/// 判定优先级：轻快主力标识（含 `mini`/`nano`/`haiku`/非推理 `flash`/≤8B 参数量等）→ 旗舰标识（`opus`/`pro`/`large`/`o1`/`o3`/`r1`/`thinking`/`gpt-5`/`chatgpt-5` 等）→ 常规主力标识（`sonnet`/`gpt-4`/`chatgpt-4`/`gpt-oss`/`deepseek-v3`/主流家族等）。
#[must_use]
pub fn infer_model_tier(model: &str) -> Option<ModelTier> {
    let trimmed = model.trim().trim_matches('/');
    let name = trimmed
        .rsplit('/')
        .next()
        .unwrap_or(trimmed)
        .trim()
        .to_ascii_lowercase();
    if name.is_empty() {
        return None;
    }
    let tokens: Vec<&str> = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    let dot_tokens: Vec<&str> = name
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '.')
        .filter(|s| !s.is_empty())
        .collect();
    let has = |needle: &str| tokens.contains(&needle);
    let has_any = |needles: &[&str]| needles.iter().any(|n| has(n));
    let has_family = |prefix: &str| {
        tokens.iter().any(|t| {
            *t == prefix
                || (t.starts_with(prefix)
                    && t.len() > prefix.len()
                    && t[prefix.len()..].bytes().all(|b| b.is_ascii_digit()))
        })
    };
    let has_small_param = dot_tokens.iter().any(|t| is_small_param_token(t));
    let is_gpt_family_token = |t: &str| t == "gpt" || t == "chatgpt";
    let has_gpt_major = |major: &str| {
        tokens.windows(2).any(|w| {
            is_gpt_family_token(w[0])
                && (w[1] == major
                    || (w[1].starts_with(major)
                        && w[1]
                            .as_bytes()
                            .get(major.len())
                            .is_some_and(u8::is_ascii_alphabetic)))
        })
    };

    let is_light_core = has_any(&[
        "mini", "nano", "haiku", "lite", "small", "tiny", "instant", "air", "scout",
    ]) || has_small_param
        || name.contains("gpt-3.5")
        || (has_family("qwen") && has("turbo"));
    let is_reasoning_flag = has_any(&["r1", "reasoner", "thinking"]);

    if is_light_core || (has("flash") && !is_reasoning_flag) {
        return Some(ModelTier::Workhorse);
    }

    if has_any(&[
        "opus", "pro", "ultra", "max", "heavy", "large", "o1", "o3", "o4", "codex",
    ]) || is_reasoning_flag
        || has_gpt_major("5")
        || name.starts_with("gpt-5")
        || name.starts_with("chatgpt-5")
    {
        return Some(ModelTier::Flagship);
    }

    if has_any(&[
        "sonnet", "plus", "coder", "chat", "medium", "gpt4", "gpt4o", "chatgpt4", "chatgpt4o",
    ]) || has_gpt_major("4")
        || name.starts_with("gpt-4")
        || name.starts_with("chatgpt-4")
        || (tokens.iter().any(|t| is_gpt_family_token(t)) && has("oss"))
        || (has_family("deepseek") && has_any(&["v3", "v4", "v2"]))
        || ["kimi", "glm", "doubao", "grok", "llama", "mistral", "qwen"]
            .iter()
            .any(|f| has_family(f))
    {
        return Some(ModelTier::Workhorse);
    }

    None
}

/// 可扩展的模型能力标签，与 `ProviderModelCapabilities` 布尔位对齐。
///
/// 未来模型持续新增音频/视频等多模态能力时，只需在此处与能力结构体同步扩展即可。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCapabilityTag {
    #[serde(alias = "image", alias = "vision", alias = "img")]
    ImageInput,
    #[serde(alias = "video", alias = "vid")]
    VideoInput,
    #[serde(alias = "audio", alias = "aud")]
    AudioInput,
    #[serde(alias = "thinking", alias = "reason")]
    Reasoning,
    Tools,
    #[serde(alias = "img_out")]
    ImageOutput,
    #[serde(alias = "vid_out")]
    VideoOutput,
    #[serde(alias = "aud_out")]
    AudioOutput,
}

impl ModelCapabilityTag {
    pub const ALL: [ModelCapabilityTag; 8] = [
        ModelCapabilityTag::ImageInput,
        ModelCapabilityTag::VideoInput,
        ModelCapabilityTag::AudioInput,
        ModelCapabilityTag::Reasoning,
        ModelCapabilityTag::Tools,
        ModelCapabilityTag::ImageOutput,
        ModelCapabilityTag::VideoOutput,
        ModelCapabilityTag::AudioOutput,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ModelCapabilityTag::ImageInput => "image_input",
            ModelCapabilityTag::VideoInput => "video_input",
            ModelCapabilityTag::AudioInput => "audio_input",
            ModelCapabilityTag::Reasoning => "reasoning",
            ModelCapabilityTag::Tools => "tools",
            ModelCapabilityTag::ImageOutput => "image_output",
            ModelCapabilityTag::VideoOutput => "video_output",
            ModelCapabilityTag::AudioOutput => "audio_output",
        }
    }

    /// 紧凑展示标签（用于 Lead 上下文智选清单，减少 token 占用）。
    pub fn short_label(self) -> &'static str {
        match self {
            ModelCapabilityTag::ImageInput => "img",
            ModelCapabilityTag::VideoInput => "vid",
            ModelCapabilityTag::AudioInput => "aud",
            ModelCapabilityTag::Reasoning => "reason",
            ModelCapabilityTag::Tools => "tools",
            ModelCapabilityTag::ImageOutput => "img_out",
            ModelCapabilityTag::VideoOutput => "vid_out",
            ModelCapabilityTag::AudioOutput => "aud_out",
        }
    }

    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "image_input" | "image" | "vision" | "img" => Ok(ModelCapabilityTag::ImageInput),
            "video_input" | "video" | "vid" => Ok(ModelCapabilityTag::VideoInput),
            "audio_input" | "audio" | "aud" => Ok(ModelCapabilityTag::AudioInput),
            "reasoning" | "thinking" | "reason" => Ok(ModelCapabilityTag::Reasoning),
            "tools" => Ok(ModelCapabilityTag::Tools),
            "image_output" | "img_out" => Ok(ModelCapabilityTag::ImageOutput),
            "video_output" | "vid_out" => Ok(ModelCapabilityTag::VideoOutput),
            "audio_output" | "aud_out" => Ok(ModelCapabilityTag::AudioOutput),
            other => Err(format!(
                "无效的能力标签 '{other}'，支持: image_input(image/vision/img), video_input(video/vid), audio_input(audio/aud), reasoning(thinking/reason), tools, image_output(img_out), video_output(vid_out), audio_output(aud_out)"
            )),
        }
    }
}

impl fmt::Display for ModelCapabilityTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_tier_round_trip_and_ordering() {
        assert!(ModelTier::Workhorse < ModelTier::Flagship);
        for tier in ModelTier::ALL {
            let json = serde_json::to_string(&tier).unwrap();
            let parsed: ModelTier = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, tier);
            assert_eq!(ModelTier::parse_str(tier.as_str()).unwrap(), tier);
        }
        // Legacy 3-tier aliases map cleanly to the 2-tier system
        assert_eq!(ModelTier::parse_str("light").unwrap(), ModelTier::Workhorse);
        assert_eq!(ModelTier::parse_str("standard").unwrap(), ModelTier::Workhorse);
        assert_eq!(ModelTier::parse_str("advanced").unwrap(), ModelTier::Flagship);
        assert_eq!(
            serde_json::from_str::<ModelTier>(r#""light""#).unwrap(),
            ModelTier::Workhorse
        );
        assert_eq!(
            serde_json::from_str::<ModelTier>(r#""standard""#).unwrap(),
            ModelTier::Workhorse
        );
        assert_eq!(
            serde_json::from_str::<ModelTier>(r#""advanced""#).unwrap(),
            ModelTier::Flagship
        );
        assert!(ModelTier::parse_str("frontier").is_err());
    }

    #[test]
    fn lenient_tier_deserializer_degrades_unknown_to_none() {
        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default, deserialize_with = "deserialize_option_model_tier_lenient")]
            tier: Option<ModelTier>,
        }
        let ok_flagship: Wrapper = serde_json::from_str(r#"{"tier":"FLAGSHIP"}"#).unwrap();
        assert_eq!(ok_flagship.tier, Some(ModelTier::Flagship));
        let legacy_adv: Wrapper = serde_json::from_str(r#"{"tier":"ADVANCED"}"#).unwrap();
        assert_eq!(legacy_adv.tier, Some(ModelTier::Flagship));
        let legacy_std: Wrapper = serde_json::from_str(r#"{"tier":"standard"}"#).unwrap();
        assert_eq!(legacy_std.tier, Some(ModelTier::Workhorse));
        let legacy_light: Wrapper = serde_json::from_str(r#"{"tier":"light"}"#).unwrap();
        assert_eq!(legacy_light.tier, Some(ModelTier::Workhorse));
        let unknown: Wrapper = serde_json::from_str(r#"{"tier":"frontier"}"#).unwrap();
        assert_eq!(unknown.tier, None);
        let missing: Wrapper = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(missing.tier, None);
    }

    #[test]
    fn normalize_model_note_collapses_whitespace_and_truncates_to_limit() {
        assert_eq!(normalize_model_note("   \n\t  "), None);
        assert_eq!(
            normalize_model_note("  前端样式强\n 响应快  "),
            Some("前端样式强 响应快".to_string())
        );
        assert_eq!(
            normalize_model_note("safe\x1b[31m\x00\x07text"),
            Some("safe[31mtext".to_string())
        );
        let long = "测".repeat(80);
        let normalized = normalize_model_note(&long).unwrap();
        assert_eq!(normalized.chars().count(), MODEL_NOTE_MAX_CHARS);
    }

    #[test]
    fn normalize_model_alias_collapses_whitespace_and_truncates_to_limit() {
        assert_eq!(normalize_model_alias("   \n\t  "), None);
        assert_eq!(
            normalize_model_alias("  主力\n 模型  "),
            Some("主力 模型".to_string())
        );
        let long = "a".repeat(MODEL_ALIAS_MAX_CHARS + 10);
        let normalized = normalize_model_alias(&long).unwrap();
        assert_eq!(normalized.chars().count(), MODEL_ALIAS_MAX_CHARS);
    }

    #[test]
    fn infer_model_tier_handles_common_families() {
        assert_eq!(infer_model_tier("gpt-4.1-mini"), Some(ModelTier::Workhorse));
        assert_eq!(infer_model_tier("openai/gpt-5-nano"), Some(ModelTier::Workhorse));
        assert_eq!(infer_model_tier("claude-3-5-haiku"), Some(ModelTier::Workhorse));
        assert_eq!(infer_model_tier("gemini-2.5-flash"), Some(ModelTier::Workhorse));
        assert_eq!(infer_model_tier("gemini-2.5-flash-lite"), Some(ModelTier::Workhorse));
        assert_eq!(infer_model_tier("o4-mini"), Some(ModelTier::Workhorse));
        assert_eq!(infer_model_tier("qwen3-turbo"), Some(ModelTier::Workhorse));
        assert_eq!(infer_model_tier("qwen2.5-turbo"), Some(ModelTier::Workhorse));
        assert_eq!(infer_model_tier("qwen2.5-1.5b"), Some(ModelTier::Workhorse));
        assert_eq!(infer_model_tier("qwen2.5-0.5b"), Some(ModelTier::Workhorse));

        assert_eq!(infer_model_tier("claude-sonnet-4"), Some(ModelTier::Workhorse));
        assert_eq!(infer_model_tier("gpt-4.1"), Some(ModelTier::Workhorse));
        assert_eq!(infer_model_tier("deepseek-chat"), Some(ModelTier::Workhorse));
        assert_eq!(infer_model_tier("qwen3-coder"), Some(ModelTier::Workhorse));
        assert_eq!(infer_model_tier("qwen3-32b"), Some(ModelTier::Workhorse));
        assert_eq!(infer_model_tier("qwen2.5-72b-instruct"), Some(ModelTier::Workhorse));
        assert_eq!(infer_model_tier("llama3.1-70b"), Some(ModelTier::Workhorse));

        assert_eq!(infer_model_tier("claude-opus-4-6"), Some(ModelTier::Flagship));
        assert_eq!(infer_model_tier("gemini-2.5-pro"), Some(ModelTier::Flagship));
        assert_eq!(infer_model_tier("gemini-2.5-flash-thinking"), Some(ModelTier::Flagship));
        assert_eq!(infer_model_tier("deepseek-r1"), Some(ModelTier::Flagship));
        assert_eq!(infer_model_tier("o3"), Some(ModelTier::Flagship));
        assert_eq!(infer_model_tier("gpt-5.4"), Some(ModelTier::Flagship));
        assert_eq!(infer_model_tier("openai:gpt-5"), Some(ModelTier::Flagship));
        assert_eq!(infer_model_tier("deepseek/deepseek-r1:free"), Some(ModelTier::Flagship));
        assert_eq!(infer_model_tier("google/gemini-2.5-flash:free"), Some(ModelTier::Workhorse));
        assert_eq!(infer_model_tier("openai/gpt-4.1-mini:online"), Some(ModelTier::Workhorse));
        assert_eq!(infer_model_tier("azure-gpt-5"), Some(ModelTier::Flagship));
        assert_eq!(infer_model_tier("openai/gpt-5/"), Some(ModelTier::Flagship));
        assert_eq!(infer_model_tier("deepseek-v4-pro"), Some(ModelTier::Flagship));

        assert_eq!(infer_model_tier("custom-private-model"), None);
        assert_eq!(infer_model_tier("   "), None);
    }

    #[test]
    fn smart_route_parity_fixture_matches_rust_tier_and_note() {
        #[derive(Deserialize)]
        struct TierCase {
            model: String,
            expected: Option<ModelTier>,
        }
        #[derive(Deserialize)]
        struct NoteCase {
            input: String,
            expected: Option<String>,
        }
        #[derive(Deserialize)]
        struct TierParseCase {
            input: String,
            expected: Option<ModelTier>,
        }
        #[derive(Deserialize)]
        struct ParityFixture {
            tier: Vec<TierCase>,
            #[serde(rename = "tierParse")]
            tier_parse: Vec<TierParseCase>,
            note: Vec<NoteCase>,
        }

        let raw = include_str!("../../../tests/fixtures/smart-route-parity.json");
        let fixture: ParityFixture =
            serde_json::from_str(raw).expect("valid smart-route-parity.json fixture");
        assert!(!fixture.tier.is_empty());
        assert!(!fixture.tier_parse.is_empty());
        assert!(!fixture.note.is_empty());

        for case in &fixture.tier_parse {
            assert_eq!(
                ModelTier::parse_str(&case.input).ok(),
                case.expected,
                "tierParse mismatch for input `{}`",
                case.input
            );
        }

        for case in &fixture.tier {
            assert_eq!(
                infer_model_tier(&case.model),
                case.expected,
                "tier mismatch for model `{}`",
                case.model
            );
        }
        for case in &fixture.note {
            assert_eq!(
                normalize_model_note(&case.input),
                case.expected,
                "note mismatch for input `{:?}`",
                case.input
            );
        }
    }

    #[test]
    fn capability_tag_aliases_and_short_labels_round_trip() {
        for tag in ModelCapabilityTag::ALL {
            assert_eq!(ModelCapabilityTag::parse_str(tag.as_str()).unwrap(), tag);
            assert_eq!(
                ModelCapabilityTag::parse_str(tag.short_label()).unwrap(),
                tag
            );
            let quoted = format!("\"{}\"", tag.short_label());
            let from_serde: ModelCapabilityTag = serde_json::from_str(&quoted).unwrap();
            assert_eq!(from_serde, tag);
        }
        assert_eq!(
            ModelCapabilityTag::parse_str("video").unwrap(),
            ModelCapabilityTag::VideoInput
        );
        assert_eq!(
            ModelCapabilityTag::parse_str("AUDIO_INPUT").unwrap(),
            ModelCapabilityTag::AudioInput
        );
        assert_eq!(
            ModelCapabilityTag::parse_str("vision").unwrap(),
            ModelCapabilityTag::ImageInput
        );
        assert_eq!(
            ModelCapabilityTag::parse_str("thinking").unwrap(),
            ModelCapabilityTag::Reasoning
        );
        assert!(ModelCapabilityTag::parse_str("quantum").is_err());
    }
}
