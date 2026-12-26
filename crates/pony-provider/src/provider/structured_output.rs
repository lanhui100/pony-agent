//! 结构化输出执行器：有界 Repair + Failover 链调度（Step 1B）。

use crate::provider::client::ProviderClient;
use crate::provider::json_schema_validator::{format_schema_repair_prompt, validate_against_schema};
use crate::provider::structured_output_wire::{
    extract_structured_value, resolve_effective_mode, structured_output_tool_def,
};
use pony_protocol::provider_types::{
    ProviderDecision, ProviderMessage, ProviderProtocol, ProviderRequest,
};
use pony_protocol::structured_output::{
    StructuredOutputError, StructuredOutputMode, StructuredOutputOutcome, StructuredOutputSpec,
};
use pony_protocol::tool_contract::ToolDefinition;

/// 面向结构化输出执行器的对象安全传输接口（为全部 `ProviderClient` 提供自动 blanket impl）。
pub trait StructuredOutputTransport {
    fn provider_id(&self) -> &str;
    fn model_id(&self) -> &str;
    fn protocol(&self) -> ProviderProtocol;
    fn call_with_tools(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
    ) -> Result<ProviderDecision, String>;
}

impl<T: ProviderClient> StructuredOutputTransport for T {
    fn provider_id(&self) -> &str {
        self.name()
    }

    fn model_id(&self) -> &str {
        self.model()
    }

    fn protocol(&self) -> ProviderProtocol {
        self.protocol().clone()
    }

    fn call_with_tools(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
    ) -> Result<ProviderDecision, String> {
        self.decide_with_tools(request, tools)
    }
}

/// 沿 `providers` 候选链执行结构化输出：
/// 1. 单模型按 `spec.mode` 调用（默认 `FunctionCalling` 强制虚拟单工具）；
/// 2. 响应提取或 JSON Schema 校验失败时，最多原地 Repair `spec.max_repair_attempts` 次；
/// 3. 上游错误或原地 Repair 耗尽后，立即 Failover 到链中下一个备选模型。
pub fn execute_structured_output(
    providers: &[&dyn StructuredOutputTransport],
    base_request: &ProviderRequest,
    spec: &StructuredOutputSpec,
) -> Result<StructuredOutputOutcome, StructuredOutputError> {
    if providers.is_empty() {
        return Err(StructuredOutputError::AllAttemptsExhausted {
            attempts: 0,
            last_error: Box::new(StructuredOutputError::UpstreamFailed {
                provider_id: "none".to_string(),
                model_id: base_request.model.clone(),
                error: "no providers configured for structured output".to_string(),
            }),
            attempted_providers: Vec::new(),
        });
    }

    let mut total_attempts: u8 = 0;
    let mut attempted_providers = Vec::with_capacity(providers.len());
    let mut last_error: Option<StructuredOutputError> = None;

    for provider in providers {
        let provider_id = provider.provider_id().to_string();
        let model_id = provider.model_id().to_string();
        attempted_providers.push(format!("{provider_id}/{model_id}"));

        let effective_mode =
            match resolve_effective_mode(spec.mode, &provider.protocol(), &provider_id) {
                Ok(mode) => mode,
                Err(err) => {
                    if providers.len() == 1 {
                        return Err(err);
                    }
                    last_error = Some(err);
                    continue;
                }
            };

        let mut req = base_request.clone();
        req.model.clone_from(&model_id);
        let mut effective_spec = spec.clone();
        effective_spec.mode = effective_mode;
        req = req.with_structured_output(effective_spec.clone());
        if let Some(desc) = spec.description.as_ref() {
            req.input.push(ProviderMessage::user(format!(
                "Structured output target `{}`: {}",
                spec.name, desc
            )));
        }

        let tools = match effective_mode {
            StructuredOutputMode::FunctionCalling | StructuredOutputMode::Auto => {
                vec![structured_output_tool_def(&effective_spec)]
            }
            StructuredOutputMode::JsonSchema => Vec::new(),
        };

        let max_local_tries = spec.max_repair_attempts.saturating_add(1);
        for local_try in 1..=max_local_tries {
            total_attempts = total_attempts.saturating_add(1);
            let decision = match provider.call_with_tools(&req, &tools) {
                Ok(decision) => decision,
                Err(err) => {
                    last_error = Some(StructuredOutputError::UpstreamFailed {
                        provider_id: provider_id.clone(),
                        model_id: model_id.clone(),
                        error: err,
                    });
                    break;
                }
            };

            let (value, raw_text) =
                match extract_structured_value(&decision, effective_mode, &provider_id, &model_id) {
                    Ok(pair) => pair,
                    Err(err) => {
                        let repair_msg = format!(
                            "Your previous output could not be parsed as valid structured JSON ({err}). \
                             Please emit valid JSON matching schema `{}`.",
                            spec.name
                        );
                        last_error = Some(err);
                        if local_try < max_local_tries {
                            req.input.push(ProviderMessage::user(repair_msg));
                            continue;
                        }
                        break;
                    }
                };

            let violations = validate_against_schema(&value, &spec.schema);
            if violations.is_empty() {
                return Ok(StructuredOutputOutcome {
                    value,
                    provider_id,
                    model_id,
                    mode_used: effective_mode,
                    attempts: total_attempts,
                    repaired: local_try > 1,
                });
            }

            let repair_prompt = format_schema_repair_prompt(spec, &violations, &raw_text);
            last_error = Some(StructuredOutputError::SchemaValidationFailed {
                provider_id: provider_id.clone(),
                model_id: model_id.clone(),
                violations,
            });
            if local_try < max_local_tries {
                req.input.push(ProviderMessage::user(repair_prompt));
            }
        }
    }

    Err(StructuredOutputError::AllAttemptsExhausted {
        attempts: total_attempts,
        last_error: Box::new(last_error.unwrap_or_else(|| {
            StructuredOutputError::UpstreamFailed {
                provider_id: "unknown".to_string(),
                model_id: base_request.model.clone(),
                error: "structured output failed with no recorded error".to_string(),
            }
        })),
        attempted_providers,
    })
}

#[cfg(test)]
#[path = "tests_structured_output.rs"]
mod tests;
