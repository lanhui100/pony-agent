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

                if ctx.state.data.is_null() {
                    ctx.state.data = Value::Object(serde_json::Map::new());
                }
                match ctx.state.data {
                    Value::Object(ref mut map) => {
                        map.insert(output_key, outcome.value.clone());
                    }
                    _ => {
                        return Err(WorkflowError::InvalidPatch {
                            reason: format!(
                                "structured llm node `{node_id}` requires ctx.state.data to be a JSON object or null"
                            ),
                        });
                    }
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
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;
    use crate::event_bus::WorkflowEventBus;
    use crate::state::{now_unix_ms, WorkflowEvent, WorkflowEventKind};
    use crate::store::WorkflowCheckpointStore;
    use pony_agent_core::agent::execution_control::ExecutionControlRegistry;
    use pony_agent_core::agent::recipes::Recipe;
    use pony_agent_core::agent::runtime::{AgentRuntime, AgentRuntimeBuilder, TurnInput};
    use pony_agent_core::agent::runtime_isolation::RuntimeIsolationScope;
    use pony_protocol::budget::CancellationToken;
    use pony_protocol::session_types::TurnHistoryMessage;
    use pony_protocol::turn_stream_types::{TurnEventSink, TurnStreamEvent};
    use serde_json::{json, Value};

    type MessageBuilder =
        Arc<dyn Fn(&WorkflowContext) -> Result<String, WorkflowError> + Send + Sync>;
    type RuntimeFactory =
        Arc<dyn Fn(&WorkflowContext) -> Result<AgentRuntime, WorkflowError> + Send + Sync>;

    enum AgentRuntimeSource {
        Shared(Arc<Mutex<AgentRuntime>>),
        Factory(RuntimeFactory),
    }

    impl Clone for AgentRuntimeSource {
        fn clone(&self) -> Self {
            match self {
                Self::Shared(rt) => Self::Shared(Arc::clone(rt)),
                Self::Factory(factory) => Self::Factory(Arc::clone(factory)),
            }
        }
    }

    /// 无头 Agent 节点配置（零布尔参数）。
    #[derive(Debug, Clone)]
    pub struct AgentNodeConfig {
        pub id: String,
        pub system_prompt: String,
        pub output_key: String,
        pub max_tool_followups: Option<usize>,
        pub max_tokens: Option<u64>,
    }

    #[derive(Debug, Clone)]
    struct SharedHistoryConfig {
        key: String,
        max_messages: usize,
    }

    #[derive(Clone)]
    struct StreamBridgeConfig {
        store: Arc<dyn WorkflowCheckpointStore>,
        event_bus: Arc<WorkflowEventBus>,
    }

    /// 构造预配置无头服务型 [`AgentRuntimeBuilder`]（独立 `RuntimeIsolationScope` + `Recipe::headless_service()` + 不可变 `system_prompt`）。
    ///
    /// 调用方可在 `.build()` 前继续挂载自定义 `tool_executor`、`provider_resolver`、`tool_surface_policy` 或 `unified_hooks`。
    pub fn build_headless_runtime_builder(
        config: &AgentNodeConfig,
        cancellation: Option<Arc<CancellationToken>>,
    ) -> Result<AgentRuntimeBuilder, String> {
        let mut builder = AgentRuntimeBuilder::new()
            .isolation_scope(Arc::new(RuntimeIsolationScope::new()))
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
        Ok(builder)
    }

    /// 便捷构造无头服务型 `AgentRuntime`（零编码工具 + 不可变 `system_prompt` + 独立隔离作用域）。
    pub fn build_headless_runtime(
        config: &AgentNodeConfig,
        cancellation: Option<Arc<CancellationToken>>,
    ) -> Result<AgentRuntime, String> {
        build_headless_runtime_builder(config, cancellation).map(AgentRuntimeBuilder::build)
    }

    /// 将无头 `AgentRuntime` 封装为标准 [`WorkflowNode`]。
    ///
    /// 支持跨阶段共享对话历史（`with_shared_history`）、按阶段指定模型（`with_provider_model`）
    /// 及实时流式事件桥接与协作取消（`with_stream_bridge`）。
    ///
    /// 并发说明：
    /// - [`AgentNode::new`] 持有一个共享 `Mutex<AgentRuntime>`，适用于单运行/串行执行场景；
    /// - 高并发多运行场景应使用 [`AgentNode::from_factory`] 为每次节点执行按需构建独立 `AgentRuntime`，
    ///   避免跨 run 竞争同一把运行时互斥锁。
    pub struct AgentNode {
        id: String,
        output_key: String,
        runtime_source: AgentRuntimeSource,
        message_builder: MessageBuilder,
        provider_id: Option<String>,
        model_id: Option<String>,
        shared_history: Option<SharedHistoryConfig>,
        stream_bridge: Option<StreamBridgeConfig>,
    }

    impl fmt::Debug for AgentNode {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            let runtime_mode = match self.runtime_source {
                AgentRuntimeSource::Shared(_) => "shared_mutex",
                AgentRuntimeSource::Factory(_) => "per_execution_factory",
            };
            f.debug_struct("AgentNode")
                .field("id", &self.id)
                .field("output_key", &self.output_key)
                .field("runtime_mode", &runtime_mode)
                .field("provider_id", &self.provider_id)
                .field("model_id", &self.model_id)
                .field("shared_history", &self.shared_history)
                .field("streaming_enabled", &self.stream_bridge.is_some())
                .finish_non_exhaustive()
        }
    }

    impl AgentNode {
        /// 使用共享 `AgentRuntime` 构造节点（内部通过 `Mutex` 串行化单节点执行；
        /// 若需多 run 无锁并发执行，请改用 [`Self::from_factory`]）。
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
                runtime_source: AgentRuntimeSource::Shared(Arc::new(Mutex::new(runtime))),
                message_builder: Arc::new(message_builder),
                provider_id: None,
                model_id: None,
                shared_history: None,
                stream_bridge: None,
            }
        }

        /// 使用无锁工厂函数构造节点：每次节点执行按当前 [`WorkflowContext`] 构建独立 [`AgentRuntime`]，
        /// 消除跨并发工作流运行的 `Mutex<AgentRuntime>` 锁竞争。
        #[must_use]
        pub fn from_factory<R, F>(
            id: impl Into<String>,
            output_key: impl Into<String>,
            runtime_factory: R,
            message_builder: F,
        ) -> Self
        where
            R: Fn(&WorkflowContext) -> Result<AgentRuntime, WorkflowError> + Send + Sync + 'static,
            F: Fn(&WorkflowContext) -> Result<String, WorkflowError> + Send + Sync + 'static,
        {
            Self {
                id: id.into(),
                output_key: output_key.into(),
                runtime_source: AgentRuntimeSource::Factory(Arc::new(runtime_factory)),
                message_builder: Arc::new(message_builder),
                provider_id: None,
                model_id: None,
                shared_history: None,
                stream_bridge: None,
            }
        }

        /// 按阶段指定推理提供方与模型覆盖（透传至 `TurnInput.provider_id` / `model_id`）。
        #[must_use]
        pub fn with_provider_model(
            mut self,
            provider_id: Option<String>,
            model_id: Option<String>,
        ) -> Self {
            self.provider_id = provider_id.filter(|s| !s.trim().is_empty());
            self.model_id = model_id.filter(|s| !s.trim().is_empty());
            self
        }

        /// 启用跨阶段共享对话历史：从 `ctx.state.data[history_key]` 读取历史并回写本轮问答，
        /// 最多保留最近 `max_messages.max(2)` 条消息（随检查点持久化、跨挂起/恢复生效）。
        #[must_use]
        pub fn with_shared_history(
            mut self,
            history_key: impl Into<String>,
            max_messages: usize,
        ) -> Self {
            self.shared_history = Some(SharedHistoryConfig {
                key: history_key.into(),
                max_messages: max_messages.max(2),
            });
            self
        }

        /// 挂载工作流事件流桥接：启用 `start_turn_stream_with_control`，将 `turn:delta` / `turn:tool`
        /// 实时持久化并广播为 [`WorkflowEventKind::NodeDelta`]，同时将 `WorkflowContext::cancel_flag`
        /// 协作桥接至 `CancellationToken`。
        #[must_use]
        pub fn with_stream_bridge(
            mut self,
            store: Arc<dyn WorkflowCheckpointStore>,
            event_bus: Arc<WorkflowEventBus>,
        ) -> Self {
            self.stream_bridge = Some(StreamBridgeConfig { store, event_bus });
            self
        }
    }

    fn load_shared_history(state_data: &Value, cfg: &SharedHistoryConfig) -> Vec<TurnHistoryMessage> {
        let Some(arr) = state_data.get(&cfg.key).and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut parsed: Vec<TurnHistoryMessage> = arr
            .iter()
            .rev()
            .filter_map(|item| serde_json::from_value::<TurnHistoryMessage>(item.clone()).ok())
            .take(cfg.max_messages)
            .collect();
        parsed.reverse();
        parsed
    }

    fn append_shared_history(
        state_data: &mut Value,
        cfg: &SharedHistoryConfig,
        node_id: &str,
        user_msg: &str,
        assistant_msg: &str,
        model_name: Option<String>,
    ) -> Result<(), WorkflowError> {
        let mut history = load_shared_history(state_data, cfg);
        history.push(TurnHistoryMessage {
            role: "user".to_string(),
            content: user_msg.to_string(),
            attachments: Vec::new(),
            turn_id: None,
            status: None,
            model_name: None,
            token_count: None,
            reasoning_content: None,
            kind: None,
        });
        history.push(TurnHistoryMessage {
            role: "assistant".to_string(),
            content: assistant_msg.to_string(),
            attachments: Vec::new(),
            turn_id: None,
            status: None,
            model_name,
            token_count: None,
            reasoning_content: None,
            kind: None,
        });
        if history.len() > cfg.max_messages {
            let drain_count = history.len() - cfg.max_messages;
            history.drain(0..drain_count);
        }
        if state_data.is_null() {
            *state_data = Value::Object(serde_json::Map::new());
        }
        let val = serde_json::to_value(&history).map_err(|err| WorkflowError::InvalidPatch {
            reason: format!("failed to serialize shared history on `{node_id}`: {err}"),
        })?;
        match state_data {
            Value::Object(ref mut map) => {
                map.insert(cfg.key.clone(), val);
                Ok(())
            }
            _ => Err(WorkflowError::InvalidPatch {
                reason: format!(
                    "agent node `{node_id}` requires ctx.state.data to be a JSON object or null"
                ),
            }),
        }
    }

    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    enum StreamTerminalState {
        #[default]
        Pending,
        Completed,
        Failed,
        Cancelled,
        Suspended,
    }

    #[derive(Default)]
    struct StreamOutcomeState {
        accumulated_text: String,
        final_text: Option<String>,
        event_id: Option<String>,
        provider_name: Option<String>,
        provider_model: Option<String>,
        error: Option<String>,
        suspend_resume_token: Option<String>,
        suspend_payload: Option<Value>,
        terminal: StreamTerminalState,
    }

    struct WorkflowTurnEventSink {
        run_id: String,
        node_id: String,
        bridge: Option<StreamBridgeConfig>,
        cancel_flag: Arc<AtomicBool>,
        cancel_token: Arc<CancellationToken>,
        outcome: Mutex<StreamOutcomeState>,
    }

    impl WorkflowTurnEventSink {
        fn emit_delta_if_active(&self, ev_payload: Value) {
            let Some(ref bridge) = self.bridge else {
                return;
            };
            if self.cancel_flag.load(Ordering::SeqCst) || self.cancel_token.is_cancelled() {
                return;
            }
            match bridge.store.append_event(
                &self.run_id,
                WorkflowEventKind::NodeDelta,
                ev_payload.clone(),
            ) {
                Ok(seq) => {
                    bridge.event_bus.publish(
                        &self.run_id,
                        WorkflowEvent {
                            seq,
                            kind: WorkflowEventKind::NodeDelta,
                            ts_ms: now_unix_ms(),
                            payload: ev_payload,
                        },
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        run_id = %self.run_id,
                        node_id = %self.node_id,
                        error = %err,
                        "failed to append workflow node delta event"
                    );
                }
            }
        }
    }

    impl TurnEventSink for WorkflowTurnEventSink {
        fn emit(&self, name: &str, payload: TurnStreamEvent) {
            let delta_to_emit = {
                let mut st = self
                    .outcome
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match name {
                    "turn:delta" => {
                        if let Some(ref text) = payload.text {
                            if !text.is_empty() {
                                st.accumulated_text.push_str(text);
                            }
                        }
                        let has_delta = payload.text.as_deref().is_some_and(|t| !t.is_empty())
                            || payload
                                .reasoning_content
                                .as_deref()
                                .is_some_and(|r| !r.is_empty());
                        has_delta.then(|| {
                            json!({
                                "nodeId": self.node_id,
                                "turnEvent": name,
                                "text": payload.text,
                                "reasoningContent": payload.reasoning_content,
                            })
                        })
                    }
                    "turn:tool" => {
                        let has_tool_info = !payload.kind.is_empty()
                            || payload.text.as_deref().is_some_and(|t| !t.is_empty());
                        has_tool_info.then(|| {
                            json!({
                                "nodeId": self.node_id,
                                "turnEvent": name,
                                "kind": payload.kind,
                                "text": payload.text,
                            })
                        })
                    }
                    "turn:completed" => {
                        if let Some(text) = payload.text {
                            if !text.is_empty() {
                                st.final_text = Some(text);
                            }
                        }
                        st.event_id = payload.event_id;
                        st.provider_name = payload.provider_name;
                        st.provider_model = payload.provider_model;
                        st.terminal = StreamTerminalState::Completed;
                        None
                    }
                    "turn:failed" => {
                        st.error = payload
                            .error
                            .or(payload.text)
                            .or_else(|| Some("agent turn failed".to_string()));
                        st.terminal = StreamTerminalState::Failed;
                        None
                    }
                    "turn:cancelled" => {
                        st.error = payload.error;
                        st.terminal = StreamTerminalState::Cancelled;
                        None
                    }
                    "turn:suspended" => {
                        let reason = payload
                            .error
                            .clone()
                            .or_else(|| payload.text.clone())
                            .unwrap_or_else(|| {
                                "agent turn suspended awaiting control resolution".to_string()
                            });
                        st.error = Some(reason.clone());
                        st.suspend_resume_token = payload
                            .event_id
                            .clone()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| {
                                (!payload.turn_id.trim().is_empty())
                                    .then(|| payload.turn_id.clone())
                            });
                        st.suspend_payload = Some(json!({
                            "nodeId": self.node_id,
                            "turnId": payload.turn_id,
                            "eventId": payload.event_id,
                            "reason": reason,
                        }));
                        st.terminal = StreamTerminalState::Suspended;
                        None
                    }
                    _ => None,
                }
            };
            if let Some(ev_payload) = delta_to_emit {
                self.emit_delta_if_active(ev_payload);
            }
        }
    }

    struct CancelBridgeGuard {
        cancel_token: Arc<CancellationToken>,
        finished: Arc<AtomicBool>,
        watcher: tokio::task::JoinHandle<()>,
    }

    impl Drop for CancelBridgeGuard {
        fn drop(&mut self) {
            self.watcher.abort();
            if !self.finished.load(Ordering::SeqCst) {
                self.cancel_token.cancel();
            }
        }
    }

    fn spawn_cancel_bridge(
        cancel_flag: &Arc<AtomicBool>,
    ) -> (Arc<CancellationToken>, Arc<AtomicBool>, CancelBridgeGuard) {
        let cancel_token = Arc::new(CancellationToken::new());
        let finished = Arc::new(AtomicBool::new(false));
        let flag_watch = Arc::clone(cancel_flag);
        let token_watch = Arc::clone(&cancel_token);
        let finished_watch = Arc::clone(&finished);
        let watcher = tokio::spawn(async move {
            while !finished_watch.load(Ordering::SeqCst) {
                if flag_watch.load(Ordering::SeqCst) {
                    token_watch.cancel();
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let guard = CancelBridgeGuard {
            cancel_token: Arc::clone(&cancel_token),
            finished: Arc::clone(&finished),
            watcher,
        };
        (cancel_token, finished, guard)
    }

    struct AgentTurnOutcome {
        assistant_message: String,
        event_id: Option<String>,
        provider_name: Option<String>,
        provider_model: Option<String>,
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
            let runtime_handle_res: Result<
                Result<AgentRuntime, Arc<Mutex<AgentRuntime>>>,
                WorkflowError,
            > = match &self.runtime_source {
                AgentRuntimeSource::Shared(rt) => Ok(Err(Arc::clone(rt))),
                AgentRuntimeSource::Factory(factory) => factory(ctx).map(Ok),
            };
            let output_key = self.output_key.clone();
            let node_id = self.id.clone();
            let provider_id = self.provider_id.clone();
            let model_id = self.model_id.clone();
            let shared_history_cfg = self.shared_history.clone();
            let stream_bridge = self.stream_bridge.clone();
            let run_id = ctx.run_id.clone();
            let session_id = ctx.session_id.clone();
            let step_index = ctx.step_index;
            let cancel_flag = Arc::clone(&ctx.cancel_flag);
            let prior_history = shared_history_cfg
                .as_ref()
                .map(|cfg| load_shared_history(&ctx.state.data, cfg))
                .unwrap_or_default();

            Box::pin(async move {
                if cancel_flag.load(Ordering::SeqCst) {
                    return Err(WorkflowError::Cancelled {
                        run_id,
                        reason: "cancelled before agent node start".to_string(),
                    });
                }
                let user_msg = user_msg_res?;
                let runtime_handle = runtime_handle_res?;
                let user_msg_for_history = user_msg.clone();

                let turn_input = TurnInput {
                    session_id: Some(session_id.clone()),
                    message: user_msg,
                    display_message: None,
                    provider_id,
                    model_id,
                    images: Vec::new(),
                    tool_authorization_mode: None,
                    reasoning_effort: None,
                    workspace_mode: None,
                    node_id: Some(node_id.clone()),
                    history: prior_history,
                    workspace_id: None,
                    harness_mode: None,
                };

                // 流式与非流式统一经由 `start_turn_stream_with_control` + `CancellationToken` + `CancelBridgeGuard`，
                // 确保无论是否启用 `with_stream_bridge`，在 `tokio::select!` 取消或丢弃 future 时都能即时中断底层 turn 并释放锁。
                let (cancel_token, finished, guard_bridge) = spawn_cancel_bridge(&cancel_flag);

                let turn_id = format!("wf-{run_id}-step-{step_index}-{node_id}");
                let run_id_for_sink = run_id.clone();
                let node_id_for_sink = node_id.clone();
                let cancel_flag_for_sink = Arc::clone(&cancel_flag);
                let cancel_token_for_sink = Arc::clone(&cancel_token);
                let outcome = tokio::task::spawn_blocking(move || {
                    let control = ExecutionControlRegistry::new();
                    control.register_turn_with_cancellation(
                        &turn_id,
                        Some(&session_id),
                        Some(&run_id_for_sink),
                        cancel_token,
                    );
                    let sink = WorkflowTurnEventSink {
                        run_id: run_id_for_sink,
                        node_id: node_id_for_sink,
                        bridge: stream_bridge,
                        cancel_flag: cancel_flag_for_sink,
                        cancel_token: cancel_token_for_sink,
                        outcome: Mutex::new(StreamOutcomeState::default()),
                    };
                    match runtime_handle {
                        Ok(owned_rt) => {
                            owned_rt.start_turn_stream_with_control(
                                &sink, &control, turn_id, turn_input,
                            );
                        }
                        Err(shared_rt) => {
                            let guard = shared_rt.lock().unwrap_or_else(|e| e.into_inner());
                            guard.start_turn_stream_with_control(
                                &sink, &control, turn_id, turn_input,
                            );
                        }
                    }
                    sink.outcome
                        .into_inner()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                })
                .await
                .map_err(|err| WorkflowError::NodeFailed {
                    node_id: node_id.clone(),
                    message: format!("agent turn task join failed: {err}"),
                })?;

                finished.store(true, Ordering::SeqCst);
                drop(guard_bridge);

                match outcome.terminal {
                    StreamTerminalState::Cancelled => {
                        return Err(WorkflowError::Cancelled {
                            run_id,
                            reason: outcome
                                .error
                                .unwrap_or_else(|| "agent turn cancelled".to_string()),
                        });
                    }
                    StreamTerminalState::Failed => {
                        return Err(WorkflowError::NodeFailed {
                            node_id,
                            message: outcome
                                .error
                                .unwrap_or_else(|| "agent turn failed".to_string()),
                        });
                    }
                    StreamTerminalState::Suspended => {
                        let reason = outcome.error.unwrap_or_else(|| {
                            "agent turn suspended awaiting control resolution".to_string()
                        });
                        let resume_token = outcome
                            .suspend_resume_token
                            .unwrap_or_else(|| format!("agent-suspend-{run_id}-{step_index}-{node_id}"));
                        let payload = outcome.suspend_payload.unwrap_or_else(|| {
                            json!({
                                "nodeId": node_id,
                                "reason": reason,
                            })
                        });
                        return Ok(NodeOutcome::Suspended {
                            reason,
                            resume_token,
                            payload,
                        });
                    }
                    StreamTerminalState::Pending => {
                        return Err(WorkflowError::NodeFailed {
                            node_id,
                            message: "agent turn ended without a terminal event".to_string(),
                        });
                    }
                    StreamTerminalState::Completed => {}
                }

                let assistant_message = outcome.final_text.unwrap_or(outcome.accumulated_text);
                let turn_outcome = AgentTurnOutcome {
                    assistant_message,
                    event_id: outcome.event_id,
                    provider_name: outcome.provider_name,
                    provider_model: outcome.provider_model,
                };

                if let Some(ref history_cfg) = shared_history_cfg {
                    append_shared_history(
                        &mut ctx.state.data,
                        history_cfg,
                        &node_id,
                        &user_msg_for_history,
                        &turn_outcome.assistant_message,
                        turn_outcome.provider_model.clone(),
                    )?;
                }

                let output_val = Value::String(turn_outcome.assistant_message);
                if ctx.state.data.is_null() {
                    ctx.state.data = Value::Object(serde_json::Map::new());
                }
                match ctx.state.data {
                    Value::Object(ref mut map) => {
                        map.insert(output_key, output_val.clone());
                    }
                    _ => {
                        return Err(WorkflowError::InvalidPatch {
                            reason: format!(
                                "agent node `{node_id}` requires ctx.state.data to be a JSON object or null"
                            ),
                        });
                    }
                }
                ctx.state.metadata.insert(
                    format!("{node_id}.agent"),
                    json!({
                        "eventId": turn_outcome.event_id,
                        "provider": turn_outcome.provider_name,
                        "model": turn_outcome.provider_model,
                    }),
                );
                Ok(NodeOutcome::Completed { output: output_val })
            })
        }
    }
}

#[cfg(feature = "agent-node")]
pub use agent_helper::{
    build_headless_runtime, build_headless_runtime_builder, AgentNode, AgentNodeConfig,
};
