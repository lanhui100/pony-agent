use pony_protocol::provider_types::{
    ProviderDecision, ProviderProtocol, ProviderRequest, ProviderResponse, ProviderStreamChunk,
};
use pony_protocol::tool_contract::{ToolCall, ToolDefinition, ToolResult};
use serde_json::Value;
use std::time::Duration;

pub trait ProviderClient {
    fn requested_name(&self) -> &str;
    fn name(&self) -> &str;
    fn model(&self) -> &str;
    fn protocol_label(&self) -> &'static str;
    /// 当前生效协议枚举（行为分叉位点统一传枚举）。
    fn protocol(&self) -> &ProviderProtocol;
    fn temperature(&self) -> f32;
    fn max_output_tokens(&self) -> u32;
    fn decide_with_tools(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
    ) -> Result<ProviderDecision, String>;
    fn decide_with_tools_stream<F>(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        on_delta: F,
    ) -> Result<ProviderDecision, String>
    where
        F: FnMut(ProviderStreamChunk);
    fn continue_with_tool_result(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        tool_call: &ToolCall,
        tool_result: &ToolResult,
    ) -> Result<ProviderResponse, String>;
    #[expect(clippy::too_many_arguments, reason = "ProviderClient trait signature")]
    fn continue_with_tool_result_stream<F>(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        tool_call: &ToolCall,
        tool_result: &ToolResult,
        on_delta: F,
    ) -> Result<ProviderResponse, String>
    where
        F: FnMut(ProviderStreamChunk);

    /// T9：带取消/时长守卫的流式决策。默认实现**忽略守卫**（测试替身无需实现），
    /// 生产实现（`ProviderManager`）必须真正把守卫接进帧循环。
    fn decide_with_tools_stream_guarded<F>(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        guard: &ProviderStreamGuard<'_>,
        on_delta: F,
    ) -> Result<ProviderDecision, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        let _ = guard;
        self.decide_with_tools_stream(request, tools, on_delta)
    }

    /// T9：带守卫的流式工具跟进（同上：默认忽略守卫）。
    #[expect(clippy::too_many_arguments, reason = "ProviderClient trait signature")]
    fn continue_with_tool_result_stream_guarded<F>(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        tool_call: &ToolCall,
        tool_result: &ToolResult,
        guard: &ProviderStreamGuard<'_>,
        on_delta: F,
    ) -> Result<ProviderResponse, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        let _ = guard;
        self.continue_with_tool_result_stream(
            request,
            tools,
            accumulated_messages,
            assistant_message,
            tool_call,
            tool_result,
            on_delta,
        )
    }

    /// 模型能力里的上下文窗口（tokens）。wave-54 C4：`llm.chat` 据此输出
    /// `gen_ai.usage.context_window` / `context_ratio`；无窗口能力 ⇒ `None`
    /// （禁止 0 占位）。默认实现返回 `None`，由具备能力信息的实现覆盖。
    fn context_window_tokens(&self) -> Option<u32> {
        None
    }
}

/// T9（W56-A）：provider 流式读循环的**取消观测 + 总时长上界**守卫。
///
/// 背景：帧循环里此前既没有取消检查（`is_stop_requested` 在生产路径恒为 `|| false`），
/// 也没有总时长上界 —— 只要上游持续吐字节，连接与 turn 就会被永久占用，`stop_turn`
/// 的取消标志不被观测。
///
/// 设计约束：
/// - 取消源**复用**既有 `ExecutionControlRegistry`（由 runtime 传入闭包），本结构不持有
///   第二套取消状态；
/// - 按 `cancel_tick` **节流**检查（默认 250ms），不是每个 chunk 都查，避免读循环热路径退化；
/// - `max_elapsed` 是**总时长**上界（默认 30min 宽松有限），只在超限时以明确错误码退出，
///   不静默截断正常的长推理流；
/// - 可注入：测试可构造极短上界 / 可控取消闭包，无需 sleep 30 分钟。
#[derive(Clone, Copy)]
pub struct ProviderStreamGuard<'a> {
    max_elapsed: Duration,
    cancel_tick: Duration,
    cancel_check: Option<&'a dyn Fn() -> bool>,
}

impl std::fmt::Debug for ProviderStreamGuard<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderStreamGuard")
            .field("max_elapsed", &self.max_elapsed)
            .field("cancel_tick", &self.cancel_tick)
            .field("has_cancel_check", &self.cancel_check.is_some())
            .finish()
    }
}

impl<'a> ProviderStreamGuard<'a> {
    /// 缺省总时长上界：30min（宽松但有限）。
    pub const DEFAULT_MAX_ELAPSED: Duration = Duration::from_secs(30 * 60);
    /// 缺省取消检查节流间隔。
    pub const DEFAULT_CANCEL_TICK: Duration = Duration::from_millis(250);
    /// 超时错误码（调用方可按前缀分类；不是静默截断）。
    pub const DEADLINE_ERROR_CODE: &'static str = "provider_stream_deadline_exceeded";
    /// 取消错误码。
    pub const CANCELLED_ERROR_CODE: &'static str = "provider_stream_cancelled";

    /// 无取消观测、仅保留缺省时长上界的守卫（等价于"未接取消源"，用于测试/同步路径）。
    pub fn without_cancel() -> ProviderStreamGuard<'static> {
        ProviderStreamGuard {
            max_elapsed: Self::DEFAULT_MAX_ELAPSED,
            cancel_tick: Self::DEFAULT_CANCEL_TICK,
            cancel_check: None,
        }
    }

    /// 接既有取消源（runtime 传 `&ExecutionControlRegistry` 派生的闭包；不新造取消状态）。
    pub fn with_cancel_check(cancel_check: &'a dyn Fn() -> bool) -> Self {
        Self {
            max_elapsed: Self::DEFAULT_MAX_ELAPSED,
            cancel_tick: Self::DEFAULT_CANCEL_TICK,
            cancel_check: Some(cancel_check),
        }
    }

    /// 全参构造（测试注入短上界 / 零节流 / 可控取消）。
    pub fn new(
        max_elapsed: Duration,
        cancel_tick: Duration,
        cancel_check: Option<&'a dyn Fn() -> bool>,
    ) -> Self {
        Self {
            max_elapsed,
            cancel_tick,
            cancel_check,
        }
    }

    pub fn max_elapsed(&self) -> Duration {
        self.max_elapsed
    }

    pub fn cancel_tick(&self) -> Duration {
        self.cancel_tick
    }

    /// 当前是否已请求取消（无取消源时恒 false，绝不静默当成"已取消"）。
    pub fn cancel_requested(&self) -> bool {
        self.cancel_check.is_some_and(|check| check())
            || super::http_client::current_http_cancellation()
                .is_some_and(|token| token.is_cancelled())
    }
}
