//! 模型分层（最多 3 级）与能力标签协议定义，供模型注册、委派池路由与工具契约共用。
//!
//! - [`ModelTier`]：同一维度（能力/智能档位）的三级划分：`light`（轻量）、`standard`（标准）、`advanced`（高阶）。
//! - [`ModelCapabilityTag`]：面向多模态与推理演进的可扩展能力标签（含图像/视频/音频输入输出、推理、工具调用），
//!   便于后续按提供商自动采集参数（如 Google / OpenAI 音视频多模态模型）时零破坏接入。

use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;

/// 模型能力/智能等级（同维度三级）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelTier {
    /// 轻量级：代码库探索、检索、摘要、简单分类等低成本任务。
    Light,
    /// 标准级：方案明确时的编码实现、单测编写、常规重构等任务。
    Standard,
    /// 高阶级：复杂架构设计、整体方案规划、疑难问题诊断等任务。
    Advanced,
}

impl ModelTier {
    pub const ALL: [ModelTier; 3] = [ModelTier::Light, ModelTier::Standard, ModelTier::Advanced];

    pub fn as_str(self) -> &'static str {
        match self {
            ModelTier::Light => "light",
            ModelTier::Standard => "standard",
            ModelTier::Advanced => "advanced",
        }
    }

    pub fn display_label_zh(self) -> &'static str {
        match self {
            ModelTier::Light => "轻量",
            ModelTier::Standard => "标准",
            ModelTier::Advanced => "高阶",
        }
    }

    /// 宽松解析（忽略大小写与首尾空白），非法值返回明确错误。
    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "light" => Ok(ModelTier::Light),
            "standard" => Ok(ModelTier::Standard),
            "advanced" => Ok(ModelTier::Advanced),
            other => Err(format!(
                "无效的模型等级 '{other}'，仅支持 light | standard | advanced"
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

    /// 紧凑展示标签（用于 Lead 上下文委派池清单，减少 token 占用）。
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
        assert!(ModelTier::Light < ModelTier::Standard);
        assert!(ModelTier::Standard < ModelTier::Advanced);
        for tier in ModelTier::ALL {
            let json = serde_json::to_string(&tier).unwrap();
            let parsed: ModelTier = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, tier);
            assert_eq!(ModelTier::parse_str(tier.as_str()).unwrap(), tier);
        }
        assert!(ModelTier::parse_str("frontier").is_err());
    }

    #[test]
    fn lenient_tier_deserializer_degrades_unknown_to_none() {
        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(default, deserialize_with = "deserialize_option_model_tier_lenient")]
            tier: Option<ModelTier>,
        }
        let ok: Wrapper = serde_json::from_str(r#"{"tier":"ADVANCED"}"#).unwrap();
        assert_eq!(ok.tier, Some(ModelTier::Advanced));
        let unknown: Wrapper = serde_json::from_str(r#"{"tier":"frontier"}"#).unwrap();
        assert_eq!(unknown.tier, None);
        let missing: Wrapper = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(missing.tier, None);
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
