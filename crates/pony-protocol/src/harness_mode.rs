//! Agent Harness 运行模式单源定义（`Standard` | `Minimal`）。
//!
//! - `Standard`：默认全功能模式，保留 40 个内建工具、Team/Goal/Todo/Plan/Skills/MCP 与完整四层提示词。
//! - `Minimal`：极简模式（借鉴 DeepSeek Harness / Pi Agent / Microsoft Freehand），仅开放
//!   Pi 风格 4 个核心工具（`Run`/`Read`/`Edit`/`Write`，视觉模型追加 `ViewImage`）与极简提示词，
//!   跳过 MCP、Team、Goal/Todo、Plan 与 Skill 目录注入，显著降低前沿强模型的首轮固定上下文开销。

use serde::{Deserialize, Serialize};
use std::fmt;

/// Agent Harness 运行模式枚举（替代 `bool` 形参，遵循 `fn_params_excessive_bools = 0`）。
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub enum HarnessMode {
    /// 默认全功能模式。
    #[default]
    Standard,
    /// 极简模式（有限核心工具 + 极简系统提示词 + 轻量状态 Meter）。
    Minimal,
}

impl HarnessMode {
    pub const fn is_minimal(self) -> bool {
        matches!(self, Self::Minimal)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Minimal => "minimal",
        }
    }

    /// 宽容解析命令行或斜杠命令输入（大小写不敏感）。
    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "standard" | "std" | "full" | "default" => Some(Self::Standard),
            "minimal" | "min" => Some(Self::Minimal),
            _ => None,
        }
    }
}

impl fmt::Display for HarnessMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 视觉输入能力枚举（替代 `bool` 形参）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VisionInputSupport {
    #[default]
    Unsupported,
    Supported,
}

impl VisionInputSupport {
    pub const fn is_supported(self) -> bool {
        matches!(self, Self::Supported)
    }
}

impl From<bool> for VisionInputSupport {
    fn from(supported: bool) -> Self {
        if supported {
            Self::Supported
        } else {
            Self::Unsupported
        }
    }
}

/// 极简模式基础核心工具集（Pi 四件套：兼顾极简 Token 与 `/rewind` / Diff 卡片 / 并发写保护）。
pub const MINIMAL_MODE_BASE_TOOLS: &[&str] = &["Run", "Read", "Edit", "Write"];

/// 视觉模型在极简模式下追加的图像查看工具。
pub const MINIMAL_MODE_VISION_TOOL: &str = "ViewImage";

/// 按视觉能力返回极简模式允许的模型可见工具名列表。
pub fn minimal_mode_allowed_tools(vision: VisionInputSupport) -> Vec<String> {
    let mut tools: Vec<String> = MINIMAL_MODE_BASE_TOOLS
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    if vision.is_supported() {
        tools.push(MINIMAL_MODE_VISION_TOOL.to_string());
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harness_mode_default_and_serde_roundtrip() {
        assert_eq!(HarnessMode::default(), HarnessMode::Standard);
        assert!(!HarnessMode::Standard.is_minimal());
        assert!(HarnessMode::Minimal.is_minimal());

        let minimal_json = serde_json::to_string(&HarnessMode::Minimal).expect("serialize");
        assert_eq!(minimal_json, "\"minimal\"");
        let parsed: HarnessMode = serde_json::from_str(&minimal_json).expect("deserialize");
        assert_eq!(parsed, HarnessMode::Minimal);
    }

    #[test]
    fn harness_mode_parse_str_aliases() {
        assert_eq!(HarnessMode::parse_str("minimal"), Some(HarnessMode::Minimal));
        assert_eq!(HarnessMode::parse_str(" MIN "), Some(HarnessMode::Minimal));
        assert_eq!(HarnessMode::parse_str("standard"), Some(HarnessMode::Standard));
        assert_eq!(HarnessMode::parse_str("full"), Some(HarnessMode::Standard));
        assert_eq!(HarnessMode::parse_str("unknown"), None);
    }

    #[test]
    fn minimal_mode_allowed_tools_respects_vision_support() {
        assert_eq!(
            minimal_mode_allowed_tools(VisionInputSupport::Unsupported),
            vec!["Run", "Read", "Edit", "Write"]
        );
        assert_eq!(
            minimal_mode_allowed_tools(VisionInputSupport::Supported),
            vec!["Run", "Read", "Edit", "Write", "ViewImage"]
        );
    }
}
