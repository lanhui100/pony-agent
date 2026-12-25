//! 结构化输出三协议 Wire 适配与响应提取（Step 1B）。
//!
//! 覆盖 OpenAI Completions / OpenAI Responses / Anthropic Messages：
//! - `FunctionCalling`：构造虚拟单工具 `__emit_structured_output` 并强制 `tool_choice`；
//! - `JsonSchema`：透传原生 `response_format` / `text.format`；
//! - 响应提取：优先读取 `assistant_message` 原始 `arguments` 字符串以精准区分 JSON 语法错与 Schema 违例。

use pony_protocol::provider_types::{ProviderDecision, ProviderProtocol};
use pony_protocol::structured_output::{
    StructuredOutputError, StructuredOutputMode, StructuredOutputSpec,
    STRUCTURED_OUTPUT_TOOL_DESC, STRUCTURED_OUTPUT_TOOL_NAME,
};
use pony_protocol::tool_contract::ToolDefinition;
use serde_json::{json, Value};

/// 构造用于 `FunctionCalling` 模式的虚拟单工具定义。
#[must_use]
pub fn structured_output_tool_def(spec: &StructuredOutputSpec) -> ToolDefinition {
    let mut schema = spec.schema.clone();
    if spec.strict {
        if let Some(map) = schema.as_object_mut() {
            let is_object = map
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t == "object");
            if is_object && !map.contains_key("additionalProperties") {
                map.insert("additionalProperties".to_string(), Value::Bool(false));
            }
        }
    }
    ToolDefinition {
        name: STRUCTURED_OUTPUT_TOOL_NAME,
        description: STRUCTURED_OUTPUT_TOOL_DESC,
        input_schema: schema,
    }
}

/// 根据目标协议解析实际生效的结构化输出模式。
pub fn resolve_effective_mode(
    mode: StructuredOutputMode,
    protocol: ProviderProtocol,
    provider_id: &str,
) -> Result<StructuredOutputMode, StructuredOutputError> {
    match mode {
        StructuredOutputMode::FunctionCalling => Ok(StructuredOutputMode::FunctionCalling),
        StructuredOutputMode::Auto => Ok(StructuredOutputMode::FunctionCalling),
        StructuredOutputMode::JsonSchema => match protocol {
            ProviderProtocol::OpenAiCompletions | ProviderProtocol::OpenAiResponses => {
                Ok(StructuredOutputMode::JsonSchema)
            }
            ProviderProtocol::AnthropicMessages => Err(StructuredOutputError::UnsupportedMode {
                provider_id: provider_id.to_string(),
                protocol: format!("{protocol:?}"),
                mode,
            }),
        },
    }
}

/// 将 `StructuredOutputSpec` 应用到 OpenAI Chat Completions 请求体。
#[must_use]
pub fn apply_structured_output_openai_completions(
    mut body: Value,
    spec: &StructuredOutputSpec,
) -> Value {
    let Some(map) = body.as_object_mut() else {
        return body;
    };
    match spec.mode {
        StructuredOutputMode::FunctionCalling | StructuredOutputMode::Auto => {
            map.insert(
                "tool_choice".to_string(),
                json!({
                    "type": "function",
                    "function": { "name": STRUCTURED_OUTPUT_TOOL_NAME }
                }),
            );
        }
        StructuredOutputMode::JsonSchema => {
            map.remove("tools");
            map.remove("tool_choice");
            let mut schema_block = json!({
                "name": spec.name,
                "schema": spec.schema,
                "strict": spec.strict,
            });
            if let Some(desc) = spec.description.as_ref() {
                schema_block["description"] = Value::String(desc.clone());
            }
            map.insert(
                "response_format".to_string(),
                json!({
                    "type": "json_schema",
                    "json_schema": schema_block,
                }),
            );
        }
    }
    body
}

/// 将 `StructuredOutputSpec` 应用到 OpenAI Responses API 请求体。
#[must_use]
pub fn apply_structured_output_openai_responses(
    mut body: Value,
    spec: &StructuredOutputSpec,
) -> Value {
    let Some(map) = body.as_object_mut() else {
        return body;
    };
    match spec.mode {
        StructuredOutputMode::FunctionCalling | StructuredOutputMode::Auto => {
            map.insert(
                "tool_choice".to_string(),
                json!({
                    "type": "function",
                    "name": STRUCTURED_OUTPUT_TOOL_NAME,
                }),
            );
        }
        StructuredOutputMode::JsonSchema => {
            map.remove("tools");
            map.remove("tool_choice");
            let mut format_block = json!({
                "type": "json_schema",
                "name": spec.name,
                "schema": spec.schema,
                "strict": spec.strict,
            });
            if let Some(desc) = spec.description.as_ref() {
                format_block["description"] = Value::String(desc.clone());
            }
            map.insert("text".to_string(), json!({ "format": format_block }));
        }
    }
    body
}

/// 将 `StructuredOutputSpec` 应用到 Anthropic Messages 请求体。
#[must_use]
pub fn apply_structured_output_anthropic(mut body: Value, spec: &StructuredOutputSpec) -> Value {
    let Some(map) = body.as_object_mut() else {
        return body;
    };
    if matches!(
        spec.mode,
        StructuredOutputMode::FunctionCalling | StructuredOutputMode::Auto
    ) {
        // Anthropic extended thinking 禁止强制 tool_choice: { type: "tool" }
        map.remove("thinking");
        map.insert(
            "tool_choice".to_string(),
            json!({
                "type": "tool",
                "name": STRUCTURED_OUTPUT_TOOL_NAME,
                "disable_parallel_tool_use": true,
            }),
        );
    }
    body
}

/// 从 `ProviderDecision` 提取原始 JSON 值与文本预览（精准区分缺调用、语法错与合法 JSON）。
pub fn extract_structured_value(
    decision: &ProviderDecision,
    mode: StructuredOutputMode,
    provider_id: &str,
    model_id: &str,
) -> Result<(Value, String), StructuredOutputError> {
    match mode {
        StructuredOutputMode::FunctionCalling | StructuredOutputMode::Auto => {
            extract_from_tool_call(decision, provider_id, model_id)
        }
        StructuredOutputMode::JsonSchema => extract_from_text(decision, provider_id, model_id),
    }
}

fn extract_from_tool_call(
    decision: &ProviderDecision,
    provider_id: &str,
    model_id: &str,
) -> Result<(Value, String), StructuredOutputError> {
    // 1. 优先读取 assistant_message 中未吞错的原始 function.arguments 字符串
    if let Some(raw_args) = decision
        .assistant_message
        .as_ref()
        .and_then(|msg| msg.get("tool_calls"))
        .and_then(Value::as_array)
        .and_then(|calls| {
            calls.iter().find_map(|call| {
                let func = call.get("function")?;
                let name = func.get("name").and_then(Value::as_str)?;
                if name == STRUCTURED_OUTPUT_TOOL_NAME {
                    func.get("arguments").and_then(Value::as_str)
                } else {
                    None
                }
            })
        })
    {
        return match serde_json::from_str::<Value>(raw_args) {
            Ok(parsed) => Ok((parsed, raw_args.to_string())),
            Err(err) => Err(StructuredOutputError::JsonParseFailed {
                provider_id: provider_id.to_string(),
                model_id: model_id.to_string(),
                raw_preview: raw_args.chars().take(240).collect(),
                reason: err.to_string(),
            }),
        };
    }

    // 2. 回退读取已解析的 tool_calls（Anthropic / Mock / Responses）
    if let Some(call) = decision
        .tool_calls
        .iter()
        .find(|call| call.name == STRUCTURED_OUTPUT_TOOL_NAME)
    {
        let raw = call.arguments.to_string();
        return Ok((call.arguments.clone(), raw));
    }

    Err(StructuredOutputError::MissingToolCall {
        provider_id: provider_id.to_string(),
        model_id: model_id.to_string(),
        output_preview: decision.output_text.chars().take(240).collect(),
    })
}

fn extract_from_text(
    decision: &ProviderDecision,
    provider_id: &str,
    model_id: &str,
) -> Result<(Value, String), StructuredOutputError> {
    let stripped = strip_markdown_json_fence(decision.output_text.trim());
    match serde_json::from_str::<Value>(stripped) {
        Ok(parsed) => Ok((parsed, stripped.to_string())),
        Err(err) => Err(StructuredOutputError::JsonParseFailed {
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
            raw_preview: stripped.chars().take(240).collect(),
            reason: err.to_string(),
        }),
    }
}

fn strip_markdown_json_fence(input: &str) -> &str {
    let trimmed = input.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest
            .strip_prefix("json")
            .or_else(|| rest.strip_prefix("JSON"))
            .unwrap_or(rest)
            .trim_start_matches(['\r', '\n']);
        if let Some(body) = after_lang.strip_suffix("```") {
            return body.trim();
        }
    }
    trimmed
}

/// 便捷适配：当 `request.structured_output()` 存在时应用 OpenAI Chat Completions 线协议约束。
#[must_use]
pub(crate) fn apply_if_requested_openai(
    body: Value,
    request: &pony_protocol::provider_types::ProviderRequest,
) -> Value {
    match request.structured_output() {
        Some(spec) => apply_structured_output_openai_completions(body, spec),
        None => body,
    }
}

/// 便捷适配：当 `request.structured_output()` 存在时应用 Anthropic Messages 线协议约束。
#[must_use]
pub(crate) fn apply_if_requested_anthropic(
    body: Value,
    request: &pony_protocol::provider_types::ProviderRequest,
) -> Value {
    match request.structured_output() {
        Some(spec) => apply_structured_output_anthropic(body, spec),
        None => body,
    }
}
