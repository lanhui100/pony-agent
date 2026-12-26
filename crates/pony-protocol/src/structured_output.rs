//! 结构化输出协议契约（Step 1B）。
//!
//! 默认优先采用 `FunctionCalling` 模式（封装为虚拟单工具 `__emit_structured_output`
//! 并强制 `tool_choice`），规避部分 OpenAI 兼容中转网关静默丢弃 `response_format` 的生产缺陷；
//! 同时支持原生 `JsonSchema` 模式与 `Auto` 自动协商。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// 虚拟单工具名称（静态常量，满足 `ToolDefinition::name: &'static str`）。
pub const STRUCTURED_OUTPUT_TOOL_NAME: &str = "__emit_structured_output";
/// 虚拟单工具静态描述（动态业务说明通过 prompt / schema 传递）。
pub const STRUCTURED_OUTPUT_TOOL_DESC: &str =
    "Emit the final structured output strictly conforming to the provided JSON Schema.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StructuredOutputMode {
    /// 默认优先：虚拟单工具 + 强制 `tool_choice`。
    #[default]
    FunctionCalling,
    /// 原生 JSON Schema 透传（OpenAI Completions `response_format` / Responses `text.format`）。
    JsonSchema,
    /// 优先 `FunctionCalling`，当协议或能力不支持强制 `tool_choice` 时自动回退 `JsonSchema`。
    Auto,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StructuredOutputSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub schema: Value,
    #[serde(default)]
    pub mode: StructuredOutputMode,
    #[serde(default = "default_strict")]
    pub strict: bool,
    /// 校验或解析失败后的单模型最大原地 Repair 次数（默认 1）。
    #[serde(default = "default_max_repair_attempts")]
    pub max_repair_attempts: u8,
}

impl StructuredOutputSpec {
    #[must_use]
    pub fn new(name: impl Into<String>, schema: Value) -> Self {
        Self {
            name: name.into(),
            description: None,
            schema,
            mode: StructuredOutputMode::FunctionCalling,
            strict: true,
            max_repair_attempts: 1,
        }
    }

    #[must_use]
    pub fn with_mode(mut self, mode: StructuredOutputMode) -> Self {
        self.mode = mode;
        self
    }

    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    #[must_use]
    pub fn with_max_repair_attempts(mut self, attempts: u8) -> Self {
        self.max_repair_attempts = attempts;
        self
    }
}

const fn default_strict() -> bool {
    true
}

const fn default_max_repair_attempts() -> u8 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaViolation {
    /// JSONPath 风格路径，如 `$.items[0].score` 或 `$`。
    pub path: String,
    pub keyword: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StructuredOutputError {
    MissingToolCall {
        provider_id: String,
        model_id: String,
        output_preview: String,
    },
    JsonParseFailed {
        provider_id: String,
        model_id: String,
        raw_preview: String,
        reason: String,
    },
    SchemaValidationFailed {
        provider_id: String,
        model_id: String,
        violations: Vec<SchemaViolation>,
    },
    UnsupportedMode {
        provider_id: String,
        protocol: String,
        mode: StructuredOutputMode,
    },
    UpstreamFailed {
        provider_id: String,
        model_id: String,
        error: String,
    },
    AllAttemptsExhausted {
        attempts: u8,
        last_error: Box<StructuredOutputError>,
        attempted_providers: Vec<String>,
    },
}

impl fmt::Display for StructuredOutputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingToolCall {
                provider_id,
                model_id,
                ..
            } => write!(
                f,
                "structured output tool call missing from {provider_id}/{model_id}"
            ),
            Self::JsonParseFailed {
                provider_id,
                model_id,
                reason,
                ..
            } => write!(
                f,
                "structured output JSON parse failed on {provider_id}/{model_id}: {reason}"
            ),
            Self::SchemaValidationFailed {
                provider_id,
                model_id,
                violations,
            } => write!(
                f,
                "structured output schema validation failed on {provider_id}/{model_id} ({} violation(s))",
                violations.len()
            ),
            Self::UnsupportedMode {
                provider_id,
                protocol,
                mode,
            } => write!(
                f,
                "structured output mode {mode:?} unsupported on {provider_id} ({protocol})"
            ),
            Self::UpstreamFailed {
                provider_id,
                model_id,
                error,
            } => write!(f, "upstream call failed on {provider_id}/{model_id}: {error}"),
            Self::AllAttemptsExhausted {
                attempts,
                last_error,
                attempted_providers,
            } => write!(
                f,
                "structured output exhausted after {attempts} attempt(s) across [{}]: {last_error}",
                attempted_providers.join(", ")
            ),
        }
    }
}

impl std::error::Error for StructuredOutputError {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StructuredOutputOutcome {
    pub value: Value,
    pub provider_id: String,
    pub model_id: String,
    pub mode_used: StructuredOutputMode,
    pub attempts: u8,
    pub repaired: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn spec_defaults_to_function_calling_strict_one_repair() {
        let spec = StructuredOutputSpec::new(
            "resume_summary",
            json!({"type": "object", "required": ["name"]}),
        );
        assert_eq!(spec.mode, StructuredOutputMode::FunctionCalling);
        assert!(spec.strict);
        assert_eq!(spec.max_repair_attempts, 1);
        let decoded: StructuredOutputSpec =
            serde_json::from_str(&serde_json::to_string(&spec).unwrap()).unwrap();
        assert_eq!(decoded, spec);
    }
}
