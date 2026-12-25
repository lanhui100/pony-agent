//! 可选节点辅助封装（严格基于 [`crate::WorkflowNode`]，核心引擎零特殊分支）。
//!
//! - [`FnNode`]：纯 Rust 异步闭包节点，用于确定性业务逻辑、校验与数据转换（不引入独立 PTC `run_code`）。
//! - `StructuredLlmNode`（需启用 `llm-node` feature）：封装 `pony_provider::execute_structured_output`。
//! - `AgentNode`（需启用 `agent-node` feature）：封装 `Recipe::headless_service()` + `immutable_system_prompt`。

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use crate::error::WorkflowError;
use crate::node::{NodeFuture, WorkflowNode};
use crate::state::{NodeOutcome, WorkflowContext};

type FnHandler =
    Arc<dyn for<'a> Fn(&'a mut WorkflowContext) -> NodeFuture<'a, Result<NodeOutcome, WorkflowError>> + Send + Sync>;

/// 纯 Rust 异步闭包节点。
pub struct FnNode {
    id: String,
    handler: FnHandler,
}

impl fmt::Debug for FnNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FnNode")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl FnNode {
    #[must_use]
    pub fn new<F>(id: impl Into<String>, handler: F) -> Self
    where
        F: for<'a> Fn(&'a mut WorkflowContext) -> NodeFuture<'a, Result<NodeOutcome, WorkflowError>>
            + Send
            + Sync
            + 'static,
    {
        Self {
            id: id.into(),
            handler: Arc::new(handler),
        }
    }

    /// 便捷构造：包装同步确定性闭包。
    #[must_use]
    pub fn sync<F>(id: impl Into<String>, handler: F) -> Self
    where
        F: Fn(&mut WorkflowContext) -> Result<NodeOutcome, WorkflowError> + Send + Sync + 'static,
    {
        let handler = Arc::new(handler);
        Self::new(id, move |ctx| {
            let h = Arc::clone(&handler);
            let res = h(ctx);
            Box::pin(async move { res })
        })
    }

    /// 便捷构造：包装不借用上下文生命周期的异步闭包（基于状态克隆回写）。
    #[must_use]
    pub fn from_async<F, Fut>(id: impl Into<String>, handler: F) -> Self
    where
        F: Fn(WorkflowContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(WorkflowContext, NodeOutcome), WorkflowError>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        Self::new(id, move |ctx| {
            let h = Arc::clone(&handler);
            let snapshot = ctx.clone();
            Box::pin(async move {
                let (updated, outcome) = h(snapshot).await?;
                *ctx = updated;
                Ok(outcome)
            })
        })
    }
}

impl WorkflowNode for FnNode {
    fn id(&self) -> &str {
        &self.id
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a mut WorkflowContext,
    ) -> NodeFuture<'a, Result<NodeOutcome, WorkflowError>> {
        (self.handler)(ctx)
    }
}

#[cfg(feature = "llm-node")]
mod llm_helper {
    use super::*;
    use pony_protocol::provider_types::{ProviderMessage, ProviderRequest};
    use pony_protocol::structured_output::StructuredOutputSpec;
    use pony_provider::provider::structured_output::{
        execute_structured_output, StructuredOutputTransport,
    };
    use serde_json::{json, Value};

    type PromptBuilder =
        Arc<dyn Fn(&WorkflowContext) -> Result<Vec<ProviderMessage>, WorkflowError> + Send + Sync>;

    /// 结构化输出 LLM 阶段节点：自动执行 Schema 校验、Repair 与 Failover。
    pub struct StructuredLlmNode {
        id: String,
        providers: Vec<Arc<dyn StructuredOutputTransport + Send + Sync>>,
        spec: StructuredOutputSpec,
        output_key: String,
        prompt_builder: PromptBuilder,
    }

    impl fmt::Debug for StructuredLlmNode {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("StructuredLlmNode")
                .field("id", &self.id)
                .field("spec_name", &self.spec.name)
                .field("output_key", &self.output_key)
                .field("provider_count", &self.providers.len())
                .finish()
        }
    }

    impl StructuredLlmNode {
        #[must_use]
        pub fn new<F>(
            id: impl Into<String>,
            providers: Vec<Arc<dyn StructuredOutputTransport + Send + Sync>>,
            spec: StructuredOutputSpec,
            output_key: impl Into<String>,
            prompt_builder: F,
        ) -> Self
        where
            F: Fn(&WorkflowContext) -> Result<Vec<ProviderMessage>, WorkflowError>
                + Send
                + Sync
                + 'static,
        {
            Self {
                id: id.into(),
                providers,
                spec,
                output_key: output_key.into(),
                prompt_builder: Arc::new(prompt_builder),
            }
        }
    }

    impl WorkflowNode for StructuredLlmNode {
        fn id(&self) -> &str {
            &self.id
        }

        fn execute<'a>(
            &'a self,
            ctx: &'a mut WorkflowContext,
        ) -> NodeFuture<'a, Result<NodeOutcome, WorkflowError>> {
            let messages_res = (self.prompt_builder)(ctx);
            let providers = self.providers.clone();
            let spec = self.spec.clone();
            let output_key = self.output_key.clone();
            let node_id = self.id.clone();

            Box::pin(async move {
                let input = messages_res?;
                let base_req = ProviderRequest {
                    model: String::new(),
                    input,
                    images: Vec::new(),
                    native_messages: Vec::new(),
                    observation: pony_protocol::provider_types::ProviderRequestObservation::default(),
                    temperature: 0.0,
                    max_output_tokens: 4096,
                };
                let outcome = tokio::task::spawn_blocking(move || {
                    let refs: Vec<&dyn StructuredOutputTransport> =
                        providers.iter().map(|p| p.as_ref() as &dyn StructuredOutputTransport).collect();
                    execute_structured_output(&refs, &base_req, &spec)
                })
                .await
                .map_err(|err| WorkflowError::NodeFailed {
                    node_id: node_id.clone(),
                    message: format!("structured llm task join failed: {err}"),
                })?
                .map_err(|err| WorkflowError::NodeFailed {
                    node_id: node_id.clone(),
                    message: err.to_string(),
                })?;

                if let Value::Object(ref mut map) = ctx.state.data {
                    map.insert(output_key, outcome.value.clone());
                }
                ctx.state.metadata.insert(
                    format!("{node_id}.structured_output"),
                    json!({
                        "providerId": outcome.provider_id,
                        "modelId": outcome.model_id,
                        "attempts": outcome.attempts,
                        "repaired": outcome.repaired,
                    }),
                );
                Ok(NodeOutcome::Completed {
                    output: outcome.value,
                })
            })
        }
    }
}

#[cfg(feature = "llm-node")]
pub use llm_helper::StructuredLlmNode;

#[cfg(feature = "agent-node")]
mod agent_helper {
    use super::*;
    use pony_agent_core::agent::recipes::Recipe;
    use pony_agent_core::agent::runtime::{AgentRuntime, AgentRuntimeBuilder, TurnInput};
    use pony_protocol::budget::CancellationToken;
    use serde_json::{json, Value};

    type MessageBuilder =
        Arc<dyn Fn(&WorkflowContext) -> Result<String, WorkflowError> + Send + Sync>;

    /// 无头 Agent 节点配置（零布尔参数）。
    #[derive(Debug, Clone)]
    pub struct AgentNodeConfig {
        pub id: String,
        pub system_prompt: String,
        pub output_key: String,
        pub max_tool_followups: Option<usize>,
        pub max_tokens: Option<u64>,
    }

    /// 便捷构造无头服务型 `AgentRuntime`（零编码工具 + 不可变 `system_prompt`）。
    pub fn build_headless_runtime(
        config: &AgentNodeConfig,
        cancellation: Option<Arc<CancellationToken>>,
    ) -> Result<AgentRuntime, String> {
        let mut builder = AgentRuntimeBuilder::new()
            .recipe(Recipe::headless_service())?
            .system_prompt(&config.system_prompt);
        if let Some(max_followups) = config.max_tool_followups {
            builder = builder.max_tool_followups(Some(max_followups));
        }
        if let Some(max_tokens) = config.max_tokens {
            builder = builder.max_tokens(Some(max_tokens));
        }
        if let Some(token) = cancellation {
            builder = builder.turn_cancellation(Some(token));
        }
        Ok(builder.build())
    }

    /// 将无头 `AgentRuntime` 封装为标准 [`WorkflowNode`]。
    pub struct AgentNode {
        id: String,
        output_key: String,
        runtime: Arc<std::sync::Mutex<AgentRuntime>>,
        message_builder: MessageBuilder,
    }

    impl fmt::Debug for AgentNode {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("AgentNode")
                .field("id", &self.id)
                .field("output_key", &self.output_key)
                .finish_non_exhaustive()
        }
    }

    impl AgentNode {
        #[must_use]
        pub fn new<F>(
            id: impl Into<String>,
            output_key: impl Into<String>,
            runtime: AgentRuntime,
            message_builder: F,
        ) -> Self
        where
            F: Fn(&WorkflowContext) -> Result<String, WorkflowError> + Send + Sync + 'static,
        {
            Self {
                id: id.into(),
                output_key: output_key.into(),
                runtime: Arc::new(std::sync::Mutex::new(runtime)),
                message_builder: Arc::new(message_builder),
            }
        }
    }

    impl WorkflowNode for AgentNode {
        fn id(&self) -> &str {
            &self.id
        }

        fn execute<'a>(
            &'a self,
            ctx: &'a mut WorkflowContext,
        ) -> NodeFuture<'a, Result<NodeOutcome, WorkflowError>> {
            let user_msg_res = (self.message_builder)(ctx);
            let runtime = Arc::clone(&self.runtime);
            let output_key = self.output_key.clone();
            let node_id = self.id.clone();

            Box::pin(async move {
                let user_msg = user_msg_res?;
                let result = tokio::task::spawn_blocking(move || {
                    let guard = runtime.lock().unwrap_or_else(|e| e.into_inner());
                    let turn_input = TurnInput {
                        session_id: None,
                        message: user_msg,
                        display_message: None,
                        provider_id: None,
                        model_id: None,
                        images: Vec::new(),
                        tool_authorization_mode: None,
                        reasoning_effort: None,
                        workspace_mode: None,
                        node_id: None,
                        history: Vec::new(),
                        workspace_id: None,
                        harness_mode: None,
                    };
                    guard.run_turn(turn_input)
                })
                .await
                .map_err(|err| WorkflowError::NodeFailed {
                    node_id: node_id.clone(),
                    message: format!("agent node task join failed: {err}"),
                })?;

                let output_val = Value::String(result.assistant_message.clone());
                if let Value::Object(ref mut map) = ctx.state.data {
                    map.insert(output_key, output_val.clone());
                }
                ctx.state.metadata.insert(
                    format!("{node_id}.agent"),
                    json!({
                        "eventId": result.event_id,
                    }),
                );
                Ok(NodeOutcome::Completed { output: output_val })
            })
        }
    }
}

#[cfg(feature = "agent-node")]
pub use agent_helper::{build_headless_runtime, AgentNode, AgentNodeConfig};
