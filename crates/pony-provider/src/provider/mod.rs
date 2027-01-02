use crate::config::{ResolvedProviderSelection, UpstreamPolicy};
#[cfg(test)]
use crate::config::{ProviderReasoningEffort, ThinkingParamPattern};
#[cfg(test)]
use crate::tool_pruner::PruneBudget;
#[cfg(test)]
use crate::retry::{is_rate_limit_error, BackoffConfig, ProviderRetryPolicy, SingleHopRetryReport};
use crate::runtime_helper::block_on;
use pony_protocol::tool_contract::{ToolCall, ToolDefinition, ToolResult};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;
use std::time::Instant;

mod openai_sse;
use self::openai_sse::{
    collect_openai_sse_message_from_response, parse_openai_sync_decision,
    parse_openai_sync_response,
};
#[cfg(test)]
use self::openai_sse::{collect_openai_sse_message, collect_openai_sse_message_from_reader};
mod responses_api;
use self::responses_api::{
    build_responses_request_body, collect_responses_sse_message_from_response,
    parse_responses_output,
};
pub mod json_schema_validator;
pub mod model_catalog;
pub mod structured_output;
pub mod structured_output_wire;
pub use self::model_catalog::fetch_model_ids;

mod fallback_body;
pub use self::fallback_body::{fallback_body_text, local_tool_followup_fallback_response};
mod openai_wire;
mod batch_followup_stream;
use self::batch_followup_stream::{
    build_openai_followup_stream_messages, build_openai_stream_assistant_message,
    replay_sync_response_as_deltas,
};
mod usage;
pub use self::openai_wire::openai_safe_tool_name;
// `extract_chat_delta_text` 在拆分前即无消费者（原文件已挂 `#[allow(dead_code)]`），
// 随函数一起留在 `openai_wire`，不在此 re-export（避免引入 unused import 噪音）。
pub use self::usage::extract_openai_usage;
pub use self::usage::normalize_token_usage;

pub use pony_protocol::provider_types::{
    tool_calls_from_single, usage_origin_from_label, BuildContextObservation,
    ContextRefreshReason, ConversationCarryMode, PrefixMutationReason, ProviderAuthType,
    ProviderDecision, ProviderMessage, ProviderProtocol, ProviderRequest,
    ProviderRequestObservation, ProviderResponse, ProviderRole, ProviderStreamChunk,
    AnthropicStreamMessage, TokenUsage, USAGE_ORIGIN_ESTIMATED_CHARS, USAGE_ORIGIN_PROVIDER,
};

mod cooldown;
mod failover;
pub use self::cooldown::*;
mod observation;
pub use self::observation::*;
mod http_client;
pub(crate) use http_client::current_http_cancellation_requested;
pub use http_client::{enter_http_cancellation_scope, HttpCancellationScopeGuard};
pub use self::http_client::*;
mod retry_ops;
pub use self::retry_ops::*;

mod wire_format;
pub use self::wire_format::*;
mod client;
pub use self::client::*;


// ── PA-171 C3：provider 限流冷却（进程级注册表，跨轮/跨 ProviderManager 存活） ──────────

/// 无 `Retry-After` 指示时的默认冷却窗口（C3-P5）。
/// PA-174 F2：`Clone` 的唯一用途是给**同步入口**派生一份带「跨 attempt 总 deadline」的
/// 执行体（见 `ProviderManager::with_aggregate_sync_deadline`）——入口方法是 `&self`，
/// 而 deadline 是 `attempt_deadline` 字段，故按值派生一份执行体，不改调用面。
#[derive(Debug, Clone)]
pub struct ProviderManager {
    config: ResolvedProviderSelection,
    /// PA-172 §2.1：上游调用策略；`new()` 时恒为 `UpstreamPolicy::default()`（G2）。
    policy: UpstreamPolicy,
    /// PA-172 §3.1：换手链；`new()` 时为 `None`（语义冻结：既有构造点零改动）。
    failover: Option<ProviderFailoverChain>,
    /// PA-172 §3.3 F-c（L3-A/L3-P B2）：**绝对截止时刻**。换手候选带的是
    /// `FAILOVER_BUDGET_MS` 预算（PA-174 F2 起，同步入口另派生一份
    /// `aggregate_sync_call_budget_ms` 预算）⇒ 每次 attempt 的 HTTP 超时都在发请求前按
    /// `min(policy, remaining)` 重算（逐 attempt deadline），而不是每次 hop 只算一次。
    attempt_deadline: Option<Instant>,
    /// PA-174 F2：同步入口的**退避上限**（同一聚合 deadline）。`None` ⇒ 退避不截断，
    /// 与既有调度逐字一致。换手候选只带 `attempt_deadline`、不带本字段 ⇒
    /// `FAILOVER_BUDGET_MS` 的既有行为零改动。
    sleep_deadline: Option<Instant>,
    /// PA-174 B2：最近一次**真实** provider 失败（PA-173 的 `last_provider_error` 同构）。
    /// 预算耗尽时用它收口，绝不让合成错误顶替真实失败。`Arc<Mutex>` 是为了让
    /// `#[derive(Clone)]` 派生的执行体与本体共享同一份记录（`post_*` 走 `&self`）。
    last_provider_error: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// P0-C：可选实例级冷却注册表；`None` 时回落进程级 `ProviderCooldownRegistry::global()`。
    cooldown_registry: Option<std::sync::Arc<ProviderCooldownRegistry>>,
}

impl ProviderManager {
    pub fn new(config: ResolvedProviderSelection) -> Self {
        Self {
            config,
            policy: UpstreamPolicy::default(),
            failover: None,
            attempt_deadline: None,
            sleep_deadline: None,
            last_provider_error: std::sync::Arc::new(std::sync::Mutex::new(None)),
            cooldown_registry: None,
        }
    }

    /// P0-C：注入实例级冷却注册表（实现多 `HostControlPlane` 冷却隔离）。
    #[must_use]
    pub fn with_cooldown_registry(
        mut self,
        registry: std::sync::Arc<ProviderCooldownRegistry>,
    ) -> Self {
        self.cooldown_registry = Some(registry);
        self
    }

    fn cooldown_registry(&self) -> &ProviderCooldownRegistry {
        match self.cooldown_registry.as_deref() {
            Some(reg) => reg,
            None => ProviderCooldownRegistry::global(),
        }
    }

    /// PA-172 §3.3 F-c：给换手候选注入绝对截止时刻（主 provider 不带 ⇒ 主跳预算不变）。
    fn with_attempt_deadline(mut self, deadline: Instant) -> Self {
        self.attempt_deadline = Some(deadline);
        self
    }

    /// PA-174 F2：给**同步调用入口**派生一份带「跨 attempt 总 deadline」的执行体。
    ///
    /// 预算 = [`crate::config::aggregate_sync_call_budget_ms`]（
    /// `min(timeout × attempts + retry_budget, 180s)`）：此前每次 attempt 各自吃满
    /// `request_timeout_ms`，重试次数由策略决定 ⇒ 同步调用总墙钟无跨 attempt 上界。
    ///
    /// 语义约束（不得扩大）：
    /// - 已带 deadline 的 manager（换手候选，`FAILOVER_BUDGET_MS`）**原样返回** ⇒ 换手预算与
    ///   换手语义零改动；
    /// - deadline 只收紧**每次 attempt 的 HTTP 超时**（`effective_attempt_timeout_ms`），
    ///   剩余为 0 时走既有「不可重试 Abort」错误，不新增重试/换手机制。
    fn with_aggregate_sync_deadline(&self) -> Self {
        if self.attempt_deadline.is_some() {
            return self.clone();
        }
        let budget_ms = crate::config::aggregate_sync_call_budget_ms(&self.policy);
        let deadline = Instant::now() + Duration::from_millis(budget_ms);
        let mut executor = self.clone();
        executor.attempt_deadline = Some(deadline);
        // 同一 deadline 同时收敛退避：否则最后一段退避（最长 8s）会越过 deadline，
        // 总墙钟被拖长一整段 backoff（PA-174 F2 的 Test Agent 物理收据即此）。
        executor.sleep_deadline = Some(deadline);
        executor
    }

    /// PA-172 §3.3 F-c：本次 attempt 的请求超时（毫秒）。
    ///
    /// 逐 attempt 重算：`min(policy.requestTimeoutMs, remaining_ms)`，唯一取值出口是
    /// [`crate::retry::failover_attempt_timeout_ms`]（禁止第二处 `min`）。
    /// 返回 `0` ⇒ 预算已耗尽，调用方必须**立即** Abort（0 次 HTTP）。
    #[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
    #[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
    fn effective_attempt_timeout_ms(&self) -> u64 {
        let Some(deadline) = self.attempt_deadline else {
            return self.policy.request_timeout_ms;
        };
        let remaining_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u64;
        // P0-2：剩余预算不足**最小可用超时** ⇒ 返回 0（调用方立即收口、0 次 HTTP），
        // 而不是发一个注定超时的秒级请求（实测 6.4s / 0ms 两种自伤终态）。
        //
        // 闸门按配置自适应：`min(全局最小可用值, request_timeout_ms)`。原因：全局 5s 是
        // 「真实上游 p50 4.67s」的物理下界，而测试替身/本地假服务会把单次超时配到 1s——
        // 用全局值兜底会把这类**合法的小超时配置**整体判死（0 次 HTTP），既弄坏换手契约，
        // 也不是本项要修的缺陷。取 `min` 后：45s 配置下末次 6.4s 仍会被拒（低于 5s 才拒），
        // 1s 配置下 1s 预算仍可正常发一次 attempt。
        let min_usable_ms = crate::config::UPSTREAM_MIN_USABLE_ATTEMPT_TIMEOUT_MS
            .min(self.policy.request_timeout_ms);
        if remaining_ms < min_usable_ms {
            return 0;
        }
        crate::retry::failover_attempt_timeout_ms(
            self.policy.request_timeout_ms,
            remaining_ms,
        )
    }

    /// F-c：预算耗尽的结构化错误（必须**不可重试** ⇒ 重试编排立即 Abort、不再白睡）。
    ///
    /// PA-174 B2：本错误**只允许**在「一次 HTTP 都没发出」（无任何真实失败可交付）时使用；
    /// 有真实失败时必须返回 [`Self::budget_exhausted_error`]（真实错误优先），否则用户会看到
    /// 一句与上游无关的预算文案，且换手判据（`failover_eligible`）永远不成立。
    fn failover_budget_exhausted_error() -> String {
        FAILOVER_BUDGET_EXHAUSTED_MSG.to_string()
    }

    /// PA-174 B2：聚合/换手预算耗尽时的收口错误——**最后一次真实 provider 错误优先**。
    ///
    /// 沿用 PA-173 的 `last_provider_error` 模式：真实错误（超时 / 5xx …）原样返回后，重试
    /// 内核与换手层仍按既有分类处理（超时/5xx 仍 eligible ⇒ 候选用自己的 deadline 继续）；
    /// 仅当从未发出任何 HTTP（无真实错误）时才退回合成错误。
    fn budget_exhausted_error(&self) -> String {
        self.last_provider_error
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .unwrap_or_else(Self::failover_budget_exhausted_error)
    }

    /// PA-174 B2：记录最近一次**真实** provider 失败（合成预算错误不覆盖）。
    fn record_provider_error(&self, error: &str) {
        if error == FAILOVER_BUDGET_EXHAUSTED_MSG {
            return;
        }
        if let Ok(mut slot) = self.last_provider_error.lock() {
            *slot = Some(error.to_string());
        }
    }

    /// PA-172 §3.1 builder：注入上游调用策略（超时/尝试次数/退避预算）。
    #[must_use]
    pub fn with_policy(mut self, policy: UpstreamPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// PA-172 §3.1 builder：注入换手链（空链等价于未开启换手）。
    #[must_use]
    pub fn with_failover(mut self, chain: ProviderFailoverChain) -> Self {
        self.failover = if chain.is_empty() { None } else { Some(chain) };
        self
    }

    /// 当前生效的上游调用策略。
    pub fn upstream_policy(&self) -> &UpstreamPolicy {
        &self.policy
    }

    /// 当前换手链（未开启时为 `None`）。
    pub fn failover_chain(&self) -> Option<&ProviderFailoverChain> {
        self.failover.as_ref()
    }

    /// PA-171 C3 + PA-172 §5 R3：冷却键四段 `requested_name|provider_name|model|base_url`。
    ///
    /// 第四段 `base_url` 是**含 base_url 防止跨 endpoint 误杀**（裁决 D68-7）：同一
    /// provider 名/模型在不同 endpoint（回环 mock、多环境网关）各有独立配额窗口，
    /// 共享冷却会把 A 环境的 429 误伤到 B 环境（红相 503 反向钉子实测被短路）。
    /// PA-172 起四段各自单射转义 + base_url 归一（见 [`cooldown_key_for`]）。
    fn cooldown_key(&self) -> String {
        cooldown_key_for(&self.config)
    }

    /// PA-171 C3：当前 provider 的剩余冷却时长（宿主/测试可观测）。
    pub fn cooldown_remaining(&self) -> Option<Duration> {
        self.cooldown_registry().remaining(&self.cooldown_key())
    }

    /// PA-171 C3：显式解除冷却（恢复开关/测试复位）。
    pub fn clear_cooldown(&self) {
        self.cooldown_registry().clear(&self.cooldown_key());
    }

    /// PA-171 C3-P1：冷却期内**发送前**短路（0 次 HTTP），文案含类别 + 恢复时间。
    #[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
    #[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
    fn ensure_not_cooling(&self) -> Result<(), String> {
        let Some(remaining) = self.cooldown_remaining() else {
            return Ok(());
        };
        let secs = remaining.as_secs().max(1);
        let class = self.cooldown_registry()
            .class_for(&self.cooldown_key())
            .unwrap_or("rate_limited");
        // nfr-baseline-wave68 `wave68_logging_events`：冷却期 0 次 HTTP，结构化日志是唯一
        // 可观测面（metrics 为结构性 N-A）。只打声明字段，不含响应正文/密钥。
        pony_observability::otel::log::log_json_with_fields(
            "warn",
            "provider_cooldown_short_circuit",
            None,
            &[
                (
                    "provider_name",
                    serde_json::json!(self.config.provider_name),
                ),
                ("model", serde_json::json!(self.config.model)),
                ("remaining_ms", serde_json::json!(remaining.as_millis() as u64)),
            ],
        );
        // L3-B ADVISORY：短路错误打标 ⇒ 重试编排全 scope 立即 Abort（不 sleep、不再 HTTP）。
        // B1795506800001：来源标记为 `short_circuit`（本轮 0 次 HTTP），与 HTTP 出口的
        // `entered`（真的收到过响应并登记冷却）区分——短窗口 429 的「预算内等待」只对后者开放。
        Err(crate::retry::append_cooldown_marker(
            &format!(
                "provider {} 处于限流冷却中（{class}），预计 {secs}s 后恢复；本次未发起请求；retry_after={secs}",
                self.config.provider_name
            ),
            crate::retry::CooldownMarkerSource::ShortCircuit,
        ))
    }

    /// PA-171 C3-P1/C3-P6：命中限流/配额才登记冷却（其余类别保留既有重试语义）。
    /// 返回 `true` = 本次确实进入/刷新了冷却（调用方据此给错误文本打冷却标记）。
    fn enter_cooldown(&self, error: &str) -> bool {
        let class = crate::retry::classify_error_class(error);
        if !matches!(class, "rate_limited" | "quota") {
            return false;
        }
        let retry_after_s = crate::retry::parse_retry_after_marker(error);
        let window_ms = crate::retry::rate_limit_window_ms(
            error,
            crate::retry::utc_now_hm(),
        )
        .unwrap_or(COOLDOWN_DEFAULT_MS)
        .clamp(1_000, COOLDOWN_MAX_MS);
        let until_unix_ms = now_unix_ms() + window_ms;
        // nfr-baseline-wave68 `wave68_logging_events`：进入冷却的结构化留痕
        // （事件名逐字；字段 = 声明清单，禁止夹带响应正文/密钥）。
        pony_observability::otel::log::log_json_with_fields(
            "warn",
            "provider_cooldown_entered",
            None,
            &[
                (
                    "provider_name",
                    serde_json::json!(self.config.provider_name),
                ),
                ("model", serde_json::json!(self.config.model)),
                ("error_class", serde_json::json!(class)),
                ("retry_after_s", serde_json::json!(retry_after_s)),
                ("until_unix_ms", serde_json::json!(until_unix_ms)),
            ],
        );
        self.cooldown_registry().enter(
            &self.cooldown_key(),
            ProviderCooldownEntry {
                until_unix_ms,
                class,
                retry_after_s,
            },
        );
        true
    }

    /// W2（additive）：当前生效的 provider 选择真值（宿主继承源）。
    ///
    /// 只读借用，不复制、不重解析；队友/子代理继承宿主 provider 时以此为准。
    pub fn selection(&self) -> &ResolvedProviderSelection {
        &self.config
    }

    pub fn requested_name(&self) -> &str {
        &self.config.requested_name
    }

    pub fn name(&self) -> &str {
        &self.config.provider_name
    }

    pub fn model(&self) -> &str {
        &self.config.model
    }

    /// 规范协议名（wire 值）。仅用于遥测/trace 落盘字符串；历史 trace 旧名不迁移。
    pub fn protocol_label(&self) -> &'static str {
        match self.config.protocol {
            ProviderProtocol::OpenAiCompletions => "openai-completions",
            ProviderProtocol::OpenAiResponses => "openai-responses",
            ProviderProtocol::AnthropicMessages => "anthropic-messages",
        }
    }

    /// 当前生效协议（行为分叉位点统一传枚举，禁止裸字符串比较）。
    pub fn protocol(&self) -> &ProviderProtocol {
        &self.config.protocol
    }

    pub fn temperature(&self) -> f32 {
        self.config.temperature
    }

    pub fn max_output_tokens(&self) -> u32 {
        self.config.max_output_tokens
    }

    pub fn reasoning_budget_tokens(&self) -> Option<u32> {
        self.config.reasoning_budget_tokens
    }

    /// 该 provider 模型是否具备流式输出能力。
    pub fn supports_streaming(&self) -> bool {
        self.config.capabilities.supports_streaming
    }

    pub fn supports_true_streaming_followup(&self) -> bool {
        if !self.config.capabilities.supports_streaming {
            return false;
        }

        // responses 与 completions 同为真流式（openai 家族判断）。
        self.config.protocol.is_openai_family()
    }

    pub fn supports_true_streaming_decision(&self) -> bool {
        self.config.capabilities.supports_streaming && self.config.protocol.is_openai_family()
    }

    pub fn context_window_tokens(&self) -> Option<u32> {
        self.config.capabilities.context_window_tokens
    }

    pub fn supports_image_input(&self) -> bool {
        self.config.capabilities.supports_image_input
    }

    pub fn supports_native_tool_transcript_replay(&self) -> bool {
        // ADR 0123：OpenAI 协议家族且具备工具能力的主流模型支持原生多轮工具流回放
        self.config.protocol.is_openai_family() && self.config.capabilities.supports_tools
    }

    /// ADR 0123 写侧唯一判定：本模型是否应把本轮（含纯文本轮）写入
    /// `provider_native_transcript`。同步与流式两条出口必须共用此判定，否则
    /// 纯文本轮缺失会造成后续工具轮的前缀失忆。
    pub fn persists_native_tool_transcript(&self) -> bool {
        self.requires_provider_native_tool_flow() || self.supports_native_tool_transcript_replay()
    }

    pub fn requires_provider_native_tool_flow(&self) -> bool {
        // responses 与 completions 共用 native tool flow（openai 家族判断）。
        self.config.protocol.is_openai_family() && self.config.capabilities.supports_reasoning
    }

    fn sanitize_request<'a>(&self, request: &'a ProviderRequest) -> std::borrow::Cow<'a, ProviderRequest> {
        if !self.supports_image_input() && !request.images.is_empty() {
            provider_log(format!(
                "warn: non-vision model {} received {} images; stripping for safety",
                self.model(),
                request.images.len()
            ));
            let mut req = request.clone();
            req.images.clear();
            std::borrow::Cow::Owned(req)
        } else {
            std::borrow::Cow::Borrowed(request)
        }
    }

    pub(super) fn sanitize_tool_result<'a>(
        &self,
        tool_result: &'a ToolResult,
    ) -> std::borrow::Cow<'a, ToolResult> {
        if !self.supports_image_input() && !tool_result.images.is_empty() {
            provider_log(format!(
                "warn: non-vision model {} received {} tool_result images; stripping for safety",
                self.model(),
                tool_result.images.len()
            ));
            let mut stripped = tool_result.clone();
            stripped.images.clear();
            std::borrow::Cow::Owned(stripped)
        } else {
            std::borrow::Cow::Borrowed(tool_result)
        }
    }

    pub(super) fn sanitize_tool_results<'a>(
        &self,
        results: &'a [ToolResult],
    ) -> std::borrow::Cow<'a, [ToolResult]> {
        if !self.supports_image_input() && results.iter().any(|r| !r.images.is_empty()) {
            let count: usize = results.iter().map(|r| r.images.len()).sum();
            provider_log(format!(
                "warn: non-vision model {} received {} batch tool_result images; stripping for safety",
                self.model(),
                count
            ));
            let stripped: Vec<ToolResult> = results
                .iter()
                .map(|r| {
                    let mut c = r.clone();
                    c.images.clear();
                    c
                })
                .collect();
            std::borrow::Cow::Owned(stripped)
        } else {
            std::borrow::Cow::Borrowed(results)
        }
    }

    /// PA-172 §3.4：**唯一参与换手的入口**——决策同步调用（压缩摘要路径
    /// `turn_prep.rs:66` 走同一方法 ⇒ 继承同一链）。
    ///
    /// F-d（位置冻结）：hop 循环在 `Self::decide_with_tools_single_hop` **之外**，而后者
    /// 内部才是 `retry_provider_scoped_with_report` 的调用点 ⇒ **每个候选各拿一份独立
    /// `RetryBudget`**（把换手塞进协议 match 闭包会让 3 个 provider 共用同一 5 次/30s
    /// 预算，"有界"变假）。流式入口（`decide_with_tools_stream*` /
    /// `continue_with_tool_result_stream*`）与 followup 入口**不参与**换手（F-g / v3 收窄）。
    pub fn decide_with_tools(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
    ) -> Result<ProviderDecision, String> {
        // 会话级粘性路由：若该会话已故障转移至健康备用模型，直接复用以保护 KV Cache 前缀。
        let mut skip_candidate_key: Option<String> = None;
        let mut sticky_failure_error: Option<String> = None;
        if let Some((sticky_result, failed_key)) =
            self.try_pinned_session_decide_with_tools(request, tools)
        {
            match sticky_result {
                Ok(decision) => return Ok(decision),
                Err(err) if failed_key.is_none() => return Err(err),
                Err(err) => {
                    skip_candidate_key = failed_key;
                    sticky_failure_error = Some(err);
                }
            }
        }
        // PA-174 F2：同步决策注入跨 attempt 总 deadline（`aggregate_sync_call_budget_ms`）。
        let executor = self.with_aggregate_sync_deadline();
        let (result, raw_error) = executor.decide_with_tools_single_hop(request, tools);
        match result {
            Ok(decision) => Ok(decision),
            Err(detail) => self.failover_decide_with_tools(
                detail,
                raw_error,
                request,
                tools,
                skip_candidate_key.as_deref(),
                sticky_failure_error.as_deref(),
            ),
        }
    }

    /// B1797239629080：按 ADR `2026-11-09-provider-failover-and-upstream-policy`，
    /// 流式入口暂不执行换手；当已配置非空换手链且 `error` 满足 [`crate::retry::failover_eligible`] 时，
    /// 经 `log_json_with_fields` 输出封闭结构化 JSON 事件（字段名与 `provider_failover_*` 对齐）。
    pub(super) fn maybe_log_deferred_stream_failover(&self, entry: &str, error: &str) {
        let Some(chain) = self.failover.as_ref() else {
            return;
        };
        if chain.is_empty() || !crate::retry::failover_eligible(error) {
            return;
        }
        let error_class = crate::retry::classify_error_class(error);
        let candidate_names: Vec<&str> = chain
            .selections
            .iter()
            .map(|selection| selection.provider_name.as_str())
            .collect();
        pony_observability::otel::log::log_json_with_fields(
            "warn",
            "provider_failover_deferred_stream_entry",
            None,
            &[
                ("entry", serde_json::json!(entry)),
                ("provider_name", serde_json::json!(self.config.provider_name)),
                ("model", serde_json::json!(self.config.model)),
                ("error_class", serde_json::json!(error_class)),
                (
                    "failover_candidates_count",
                    serde_json::json!(candidate_names.len()),
                ),
                ("failover_candidates", serde_json::json!(candidate_names)),
            ],
        );
    }

    /// 单跳决策（既有语义逐字保留：无换手、无策略外行为）。
    /// 返回 `(结果, 最后一次 attempt 的**原始**错误文本)`。
    ///
    /// 原始错误（含 `provider 返回错误状态：<code> …；响应正文：` 头部）与重试编排最终返回的
    /// 结构化详情是两份东西：不换手时必须原样上抛原始错误（§3.2 反向钉子：400/500 不得被
    /// 换手层改写成只剩响应正文），换手耗尽时按 F-e 交付结构化详情 + 标记。
    fn decide_with_tools_single_hop(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
    ) -> (Result<ProviderDecision, String>, Option<String>) {
        let request_cow = self.sanitize_request(request);
        let request = request_cow.as_ref();
        provider_log(format!(
            "decision:start requested={} provider={} protocol={} model={} tools={} api_key_present={} ",
            self.config.requested_name,
            self.config.provider_name,
            self.protocol_label(),
            request.model,
            tools.len(),
            self.config.api_key.is_some()
        ));
        if self.config.api_key.is_none() {
            let error = format!(
                "provider {} missing API key; please save a key in the model config page (field: {}).",
                self.config.provider_name, self.config.api_key_env_var
            );
            provider_log(format!("decision:error {error}"));
            return (Err(error), None);
        }

        let mut raw_error: Option<String> = None;
        let result = retry_provider_timeout_with_policy_deadline(
            "decision",
            &self.policy,
            self.sleep_deadline,
            || {
                let outcome = match self.config.protocol {
                    ProviderProtocol::OpenAiCompletions => {
                        self.send_openai_tool_decision_request(request, tools)
                    }
                    ProviderProtocol::OpenAiResponses => {
                        self.send_responses_tool_decision_request(request, tools)
                    }
                    ProviderProtocol::AnthropicMessages => {
                        self.send_anthropic_tool_decision_request(request, tools)
                    }
                };
                if let Err(error) = &outcome {
                    raw_error = Some(error.clone());
                }
                outcome
            },
        );

        let result = match result {
            Ok(decision) => {
                provider_log(format!(
                    "decision:success mode={} tool_call={} output_preview={} ",
                    decision.provider_mode,
                    decision
                        .tool_call
                        .as_ref()
                        .map_or("none", |call| call.name.as_str()),
                    preview_text(&decision.output_text, 120)
                ));
                Ok(decision)
            }
            Err(error) => {
                provider_log(format!("decision:error {error}"));
                Err(error)
            }
        };
        (result, raw_error)
    }

    /// 无守卫版本（保持既有调用面与测试替身语义；取消与时长上界不生效）。
    pub fn decide_with_tools_stream<F>(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        on_delta: F,
    ) -> Result<ProviderDecision, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        self.decide_with_tools_stream_bounded(
            &ProviderStreamGuard::without_cancel(),
            request,
            tools,
            on_delta,
        )
    }

    /// T9：带守卫的流式决策 —— runtime 生产路径由此进入，取消/时长上界真正生效。
    pub fn decide_with_tools_stream_bounded<F>(
        &self,
        guard: &ProviderStreamGuard<'_>,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        mut on_delta: F,
    ) -> Result<ProviderDecision, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        // 会话级粘性路由（流式路径）：已钉住健康备用模型时直接复用以保持 KV Cache 热态；
        // 若用户取消，保留钉住并直接上抛；若在未输出任何可见 Text 增量前发生可换手失败，解除钉住并回落主链。
        if let Some((cache_key, pinned)) = self.pinned_session_target(request) {
            let (hop_manager, hop_request) = self.build_failover_hop(&pinned, request, None);
            let mut saw_visible = false;
            let (sticky_res, raw_error) = hop_manager.decide_with_tools_stream_bounded_inner(
                guard,
                &hop_request,
                tools,
                |chunk| {
                    if matches!(chunk, ProviderStreamChunk::Text(_)) {
                        saw_visible = true;
                    }
                    on_delta(chunk);
                },
            );
            match sticky_res {
                Ok(mut decision) => {
                    self.cooldown_registry()
                        .pin_session_failover(cache_key, &self.config, &pinned);
                    if !hop_request.model.trim().is_empty() {
                        decision.served_model = Some(hop_request.model);
                    }
                    return Ok(decision);
                }
                Err(err) => {
                    let cancelled = guard.cancel_requested()
                        || err.starts_with(ProviderStreamGuard::CANCELLED_ERROR_CODE);
                    if cancelled {
                        return Err(err);
                    }
                    self.cooldown_registry()
                        .clear_session_failover(cache_key, &self.config);
                    let verdict_source = raw_error.as_deref().unwrap_or(err.as_str());
                    if saw_visible || !crate::retry::failover_eligible(verdict_source) {
                        return Err(err);
                    }
                }
            }
        }
        self.decide_with_tools_stream_bounded_inner(guard, request, tools, on_delta)
            .0
    }

    fn decide_with_tools_stream_bounded_inner<F>(
        &self,
        guard: &ProviderStreamGuard<'_>,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        on_delta: F,
    ) -> (Result<ProviderDecision, String>, Option<String>)
    where
        F: FnMut(ProviderStreamChunk),
    {
        let request_cow = self.sanitize_request(request);
        let request = request_cow.as_ref();
        provider_log(format!(
            "decision:start mode=stream requested={} provider={} protocol={} model={} tools={} api_key_present={} ",
            self.config.requested_name,
            self.config.provider_name,
            self.protocol_label(),
            request.model,
            tools.len(),
            self.config.api_key.is_some()
        ));
        if self.config.api_key.is_none() {
            let error = format!(
                "provider {} missing API key; please save a key in the model config page (field: {}).",
                self.config.provider_name, self.config.api_key_env_var
            );
            provider_log(format!("decision:error {error}"));
            return (Err(error), None);
        }

        let on_delta_cell = std::cell::RefCell::new(on_delta);
        // B1795488338107 评审 B1：与 followup 流式臂同构——已发出可见文本增量后禁止自动
        // 重试（否则 attempt 1 的半截正文与 attempt 2 的输出会重复上屏，且污染首字延迟）。
        let emitted_visible = std::cell::Cell::new(false);
        let mut raw_error: Option<String> = None;
        let result = retry_provider_decision_stream_with_policy(
            "decision_stream",
            &self.policy,
            || {
                let mut delta_sink = on_delta_cell.borrow_mut();
                let mut record_visible = |chunk: ProviderStreamChunk| {
                    if matches!(chunk, ProviderStreamChunk::Text(_)) {
                        emitted_visible.set(true);
                    }
                    delta_sink(chunk);
                };
                let outcome = match self.config.protocol {
                    ProviderProtocol::OpenAiCompletions => self
                        .send_openai_tool_decision_stream_request(
                            guard,
                            request,
                            tools,
                            &mut record_visible,
                        ),
                    ProviderProtocol::OpenAiResponses => self
                        .send_responses_tool_decision_stream_request(
                            guard,
                            request,
                            tools,
                            &mut record_visible,
                        ),
                    ProviderProtocol::AnthropicMessages => {
                        self.send_anthropic_tool_decision_request(request, tools)
                    }
                };
                if let Err(error) = &outcome {
                    raw_error = Some(error.clone());
                }
                outcome
            },
            &|| emitted_visible.get(),
        );

        match result {
            Ok(decision) => {
                provider_log(format!(
                    "decision:success mode={} tool_call={} output_preview={} ",
                    decision.provider_mode,
                    decision
                        .tool_call
                        .as_ref()
                        .map_or("none", |call| call.name.as_str()),
                    preview_text(&decision.output_text, 120)
                ));
                (Ok(decision), None)
            }
            Err(error) => {
                let cancelled = guard.cancel_requested()
                    || error.starts_with(ProviderStreamGuard::CANCELLED_ERROR_CODE);
                if !cancelled && !emitted_visible.get() {
                    let verdict_source = raw_error.as_deref().unwrap_or(error.as_str());
                    self.maybe_log_deferred_stream_failover(
                        "decide_with_tools_stream_bounded",
                        verdict_source,
                    );
                }
                provider_log(format!("decision:error {error}"));
                (Err(error), raw_error)
            }
        }
    }

    pub fn continue_with_tool_result(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        tool_call: &ToolCall,
        tool_result: &ToolResult,
    ) -> Result<ProviderResponse, String> {
        // 会话级粘性路由（同步 1:1 工具跟进）：保持同回合内与 decide 一致的目标模型。
        if let Some((cache_key, pinned)) = self.pinned_session_target(request) {
            let base_messages = accumulated_messages.clone();
            let (hop_manager, hop_request) = self.build_failover_hop(&pinned, request, None);
            match hop_manager.continue_with_tool_result(
                &hop_request,
                tools,
                accumulated_messages,
                assistant_message,
                tool_call,
                tool_result,
            ) {
                Ok(response) if response.provider_mode != "fallback" => {
                    self.cooldown_registry()
                        .pin_session_failover(cache_key, &self.config, &pinned);
                    return Ok(response);
                }
                Ok(_) => {
                    self.cooldown_registry()
                        .clear_session_failover(cache_key, &self.config);
                    *accumulated_messages = base_messages;
                }
                Err(err) => {
                    self.cooldown_registry()
                        .clear_session_failover(cache_key, &self.config);
                    *accumulated_messages = base_messages;
                    if !crate::retry::failover_eligible(&err) {
                        return Err(err);
                    }
                }
            }
        }
        // PA-174 F2：同步（1:1）followup 注入跨 attempt 总 deadline；协议分支内的所有
        // 真实请求都经 `executor` 发出（日志/策略仍读 `self`，取值逐字相同）。
        let executor = self.with_aggregate_sync_deadline();
        let request_cow = self.sanitize_request(request);
        let request = request_cow.as_ref();
        let tool_result_cow = self.sanitize_tool_result(tool_result);
        let tool_result = tool_result_cow.as_ref();
        provider_log(format!(
            "followup:start mode=sync requested={} provider={} protocol={} model={} tool={} tool_status={} tool_output_preview={} ",
            self.config.requested_name,
            self.config.provider_name,
            self.protocol_label(),
            request.model,
            tool_call.name,
            tool_result.status,
            preview_text(&tool_result.output, 160)
        ));
        if self.config.api_key.is_none() {
            let error = format!(
                "provider {} missing API key; please save a key in the model config page (field: {}).",
                self.config.provider_name, self.config.api_key_env_var
            );
            provider_log(format!("followup:error {error}"));
            return Err(error);
        }

        // PA-174 F1：1:1 与批量同构的两条约束——(1) 每次 attempt 从进入本入口时的
        // pristine base 重建转录（构造器每次尝试都回写 `*accumulated_messages`，
        // 不重置 ⇒ 重试把 assistant + tool 再追加一遍）；(2) 重试内核耗尽时返回
        // `extract_provider_error_detail`（只剩响应正文、空正文 ⇒ 空串），故逐次记录原始
        // 错误并在收口处替换降级结果。成功 = base + 恰好 1 次追加。
        let base_messages = accumulated_messages.clone();
        match self.config.protocol {
            ProviderProtocol::OpenAiCompletions => {
                let mut last_provider_error: Option<String> = None;
                retry_provider_followup_timeout_with_policy_deadline(
                    "followup_sync",
                    &self.policy,
                    executor.sleep_deadline,
                    || {
                        accumulated_messages.clone_from(&base_messages);
                        executor.send_openai_tool_followup_request(
                            request,
                            tools,
                            accumulated_messages,
                            assistant_message,
                            tool_call,
                            tool_result,
                        )
                        .inspect_err(|error| {
                            last_provider_error = Some(error.clone());
                        })
                    },
                )
                .map_err(|degraded| last_provider_error.unwrap_or(degraded))
                .or_else(|error| {
                    provider_log(format!(
                        "followup:local-fallback protocol=openai provider={} model={} reason={}",
                        self.config.provider_name, request.model, error
                    ));
                    Ok(local_tool_followup_fallback_response(
                        request,
                        tool_call,
                        tool_result,
                        error,
                    ))
                })
            }
            ProviderProtocol::OpenAiResponses => {
                // sync 失败本地 fallback 语义与 completions 分支对齐。
                let mut last_provider_error: Option<String> = None;
                retry_provider_followup_timeout_with_policy_deadline(
                    "followup_sync",
                    &self.policy,
                    executor.sleep_deadline,
                    || {
                        accumulated_messages.clone_from(&base_messages);
                        executor.send_responses_tool_followup_request(
                            request,
                            tools,
                            accumulated_messages,
                            assistant_message,
                            tool_call,
                            tool_result,
                        )
                        .inspect_err(|error| {
                            last_provider_error = Some(error.clone());
                        })
                    },
                )
                .map_err(|degraded| last_provider_error.unwrap_or(degraded))
                .or_else(|error| {
                    provider_log(format!(
                        "followup:local-fallback protocol=openai-responses provider={} model={} reason={}",
                        self.config.provider_name, request.model, error
                    ));
                    Ok(local_tool_followup_fallback_response(
                        request,
                        tool_call,
                        tool_result,
                        error,
                    ))
                })
            }
            // PA-174 F1-b/F1-c：Anthropic 1:1 臂此前**无重试壳**（单次 5xx 即终态），
            // 与 OpenAI 臂行为分叉；此臂没有本地 fallback，耗尽后必须原样上抛原始错误。
            ProviderProtocol::AnthropicMessages => {
                let mut last_provider_error: Option<String> = None;
                retry_provider_followup_timeout_with_policy_deadline(
                    "followup_sync",
                    &self.policy,
                    executor.sleep_deadline,
                    || {
                        accumulated_messages.clone_from(&base_messages);
                        executor.send_anthropic_tool_followup_request(
                            request,
                            tools,
                            accumulated_messages,
                            assistant_message,
                            tool_call,
                            tool_result,
                        )
                        .inspect_err(|error| {
                            last_provider_error = Some(error.clone());
                        })
                    },
                )
                .map_err(|degraded| last_provider_error.unwrap_or(degraded))
            }
        }
    }

    /// 无守卫版本（保持既有调用面与测试替身语义）。
    #[expect(clippy::too_many_arguments, reason = "explicit parameter list preserves stable internal/public call-site contract")]
    pub fn continue_with_tool_result_stream<F>(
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
        F: FnMut(ProviderStreamChunk),
    {
        self.continue_with_tool_result_stream_bounded(
            &ProviderStreamGuard::without_cancel(),
            request,
            tools,
            accumulated_messages,
            assistant_message,
            tool_call,
            tool_result,
            on_delta,
        )
    }

    /// T9：带守卫的流式工具跟进（runtime 生产路径）。
    #[expect(clippy::too_many_arguments, reason = "保持既有内部调用签名以维持跨模块契约")]
    pub fn continue_with_tool_result_stream_bounded<F>(
        &self,
        guard: &ProviderStreamGuard<'_>,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        tool_call: &ToolCall,
        tool_result: &ToolResult,
        mut on_delta: F,
    ) -> Result<ProviderResponse, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        // B254 C3：流式 followup 不再回退同步缓冲通道，故这里不派生聚合 deadline
        // （180s 每轮预算只约束同步调用；流式 attempt 沿用 guard 的取消预算）。
        let request_cow = self.sanitize_request(request);
        let request = request_cow.as_ref();
        let tool_result_cow = self.sanitize_tool_result(tool_result);
        let tool_result = tool_result_cow.as_ref();
        if !self.config.capabilities.supports_streaming {
            let response = match self.continue_with_tool_result(
                request,
                tools,
                accumulated_messages,
                assistant_message,
                tool_call,
                tool_result,
            ) {
                Ok(response) => response,
                Err(error) => {
                    let cancelled = guard.cancel_requested()
                        || error.starts_with(ProviderStreamGuard::CANCELLED_ERROR_CODE);
                    let emitted_visible = false;
                    if !cancelled && !emitted_visible {
                        self.maybe_log_deferred_stream_failover(
                            "continue_with_tool_result_stream_bounded",
                            &error,
                        );
                    }
                    return Err(error);
                }
            };
            replay_sync_response_as_deltas(&response, &mut on_delta);
            return Ok(response);
        }

        self.dispatch_followup_stream_bounded(
            guard,
            request,
            tools,
            accumulated_messages,
            assistant_message,
            std::slice::from_ref(tool_call),
            std::slice::from_ref(tool_result),
            on_delta,
        )
    }

    // ───────────────────── D2（P1-1 切片二）：批量工具结果 followup 入口 ─────────────────────
    //
    // 分派顺序**不可变**（设计 `multi-tool-call-execution.md` §6）：
    //   1) `calls.len() != results.len()` ⇒ 立刻 `Err`，**不构造任何请求**（零 HTTP）；
    //   2) `calls.len() == 1` ⇒ 逐字委派既有 1:1 入口（N=1 行为零改动，靠既有用例回归）；
    //   3) `N > 1` ⇒ D1b 批量构造器组装 messages，复用既有 `post_*` 通道与解析尾巴。
    // 既有 1:1 入口与 `turn_stream.rs` / `turn_sync.rs` 调用面**不动**：批量语义只在 D3 接线后生效。

    /// D2：批量工具结果 followup（同步）。
    ///
    /// 参数语义与 1:1 入口一致，只是 `calls`/`results` 为**按执行顺序**的整批；
    /// `accumulated_messages` 与 1:1 路径一样被更新为「含本次回填的完整转录」。
    pub fn continue_with_tool_results(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        calls: &[ToolCall],
        results: &[ToolResult],
    ) -> Result<ProviderResponse, String> {
        // 1) 长度不匹配：先于任何请求构造 / provider 日志 / 鉴权检查早退。
        if calls.len() != results.len() {
            return Err(format!(
                "tool_calls/tool_results length mismatch: calls={} results={}",
                calls.len(),
                results.len()
            ));
        }
        if calls.is_empty() {
            return Err("tool_calls/tool_results must not be empty".to_string());
        }
        // 2) N=1：逐字委派既有 1:1 入口（不复制其逻辑）。
        if calls.len() == 1 {
            return self.continue_with_tool_result(
                request,
                tools,
                accumulated_messages,
                assistant_message,
                &calls[0],
                &results[0],
            );
        }

        // 3) N>1：批量回填（先检查会话粘性路由，避免同回合内主备乒乓）。
        if let Some((cache_key, pinned)) = self.pinned_session_target(request) {
            let base_messages = accumulated_messages.clone();
            let (hop_manager, hop_request) = self.build_failover_hop(&pinned, request, None);
            match hop_manager.continue_with_tool_results(
                &hop_request,
                tools,
                accumulated_messages,
                assistant_message,
                calls,
                results,
            ) {
                Ok(response) => {
                    self.cooldown_registry()
                        .pin_session_failover(cache_key, &self.config, &pinned);
                    return Ok(response);
                }
                Err(err) => {
                    self.cooldown_registry()
                        .clear_session_failover(cache_key, &self.config);
                    *accumulated_messages = base_messages;
                    if !crate::retry::failover_eligible(&err) {
                        return Err(err);
                    }
                }
            }
        }
        // PA-174 F2：同步批量 followup 同样注入跨 attempt 总 deadline（所有真实请求经
        // `executor` 发出）；N=1 分支已委派 1:1 入口，其自身注入同一预算。
        let executor = self.with_aggregate_sync_deadline();
        let request_cow = self.sanitize_request(request);
        let request = request_cow.as_ref();
        let results_cow = self.sanitize_tool_results(results);
        let results = results_cow.as_ref();
        provider_log(format!(
            "followup:start mode=sync-batch requested={} provider={} protocol={} model={} calls={} ",
            self.config.requested_name,
            self.config.provider_name,
            self.protocol_label(),
            request.model,
            calls.len()
        ));
        if self.config.api_key.is_none() {
            let error = format!(
                "provider {} missing API key; please save a key in the model config page (field: {}).",
                self.config.provider_name, self.config.api_key_env_var
            );
            provider_log(format!("followup:error {error}"));
            return Err(error);
        }

        // PA-173 D3：批量 followup 必须与 1:1 路径**同等重试**（复用同一
        // `provider_timeout_backoff_config_for` 退避；label 用 `followup_sync_batch`，与 1:1
        // 的 `followup_sync` 不冲突）。预算耗尽后原始错误原样上抛，不做本地 fallback
        // （批量路径无 fallback helper，契约也不新增）。
        //
        // 转录去重（本卡新增，非 1:1 照抄）：批量构造器在**每次尝试内**写回
        // `accumulated_messages`（`openai_followup_messages_for_tool_results` /
        // `anthropic_followup_messages_for_tool_results`）。若重试沿用上次写回结果作 base，
        // 上游会收到重复 tool_use/tool_result——这是加壳后**新引入**的回归，故每次尝试前
        // 都把 `accumulated_messages` 重置为进入批量 dispatch 时的 pristine 快照：
        // 成功 = base + 恰好 1 次追加；**失败 = 停在最后一次尝试写入后的转录（无回滚，
        // 与 1:1 同构）**——调用方拿到 Err 后不应再把该转录当作干净 base 复用。
        // 1:1 路径（`openai_messages_with_tool_result` 同族）的同类重复追加仍是
        // **既有缺陷**，登记后续卡，本卡不改其行为。
        //
        // 错误保真（本卡新增）：重试内核耗尽时返回 `extract_provider_error_detail`（只留
        // 「响应正文：」后 400 字，空正文 ⇒ 空串）。批量路径此前不经过重试壳、直接返回完整
        // 错误，加壳后不得让错误退化，故逐次记录**最后一次尝试的原始错误**并在收口处替换
        // 降级结果（绝不返回空串）。1:1 路径的同类降级是既有问题，本卡不动。
        let base_messages = accumulated_messages.clone();
        let mut last_provider_error: Option<String> = None;
        let outcome = match self.config.protocol {
            ProviderProtocol::OpenAiCompletions => retry_provider_followup_timeout_with_policy_deadline(
                "followup_sync_batch",
                &self.policy,
                executor.sleep_deadline,
                || {
                    accumulated_messages.clone_from(&base_messages);
                    executor.send_openai_tool_followup_batch_request(
                        request,
                        tools,
                        accumulated_messages,
                        assistant_message,
                        calls,
                        results,
                    )
                    .inspect_err(|error| {
                        last_provider_error = Some(error.clone());
                    })
                },
            ),
            ProviderProtocol::OpenAiResponses => retry_provider_followup_timeout_with_policy_deadline(
                "followup_sync_batch",
                &self.policy,
                executor.sleep_deadline,
                || {
                    accumulated_messages.clone_from(&base_messages);
                    executor.send_responses_tool_followup_batch_request(
                        request,
                        tools,
                        accumulated_messages,
                        assistant_message,
                        calls,
                        results,
                    )
                    .inspect_err(|error| {
                        last_provider_error = Some(error.clone());
                    })
                },
            ),
            ProviderProtocol::AnthropicMessages => retry_provider_followup_timeout_with_policy_deadline(
                "followup_sync_batch",
                &self.policy,
                executor.sleep_deadline,
                || {
                    accumulated_messages.clone_from(&base_messages);
                    executor.send_anthropic_tool_followup_batch_request(
                        request,
                        tools,
                        accumulated_messages,
                        assistant_message,
                        calls,
                        results,
                    )
                    .inspect_err(|error| {
                        last_provider_error = Some(error.clone());
                    })
                },
            ),
        };
        // 耗尽时退回最后一次尝试的**原始**错误（含状态码/耗时/正文）。
        outcome.map_err(|degraded| last_provider_error.unwrap_or(degraded))
    }

    /// 基于已更新的 `request` 与当前 turn 前置已闭合工具批次重建干净的 `accumulated_messages`
    /// （供 ToolFollowup 溢出自救重装配上下文后重发当前批使用）。
    pub fn rebuild_followup_messages_for_batches(
        &self,
        request: &ProviderRequest,
        batches: &[(Option<Value>, Vec<ToolCall>, Vec<ToolResult>)],
    ) -> Result<Vec<Value>, String> {
        let mut acc: Vec<Value> = Vec::new();
        for (assistant_message, calls, results) in batches {
            if calls.len() != results.len() {
                return Err(format!(
                    "tool_calls/tool_results length mismatch: calls={} results={}",
                    calls.len(),
                    results.len()
                ));
            }
            if calls.is_empty() {
                continue;
            }
            if calls.len() == 1 {
                match self.config.protocol {
                    ProviderProtocol::OpenAiCompletions => {
                        let messages = normalize_openai_messages(openai_messages_with_tool_result(
                            request,
                            &mut acc,
                            assistant_message.as_ref(),
                            &calls[0],
                            &results[0],
                        ));
                        acc = messages;
                    }
                    ProviderProtocol::OpenAiResponses => {
                        let messages = openai_messages_with_tool_result(
                            request,
                            &mut acc,
                            assistant_message.as_ref(),
                            &calls[0],
                            &results[0],
                        );
                        acc = messages;
                    }
                    ProviderProtocol::AnthropicMessages => {
                        let _ = anthropic_messages_with_tool_result(
                            request,
                            &mut acc,
                            assistant_message.as_ref(),
                            &calls[0],
                            &results[0],
                        );
                    }
                }
            } else {
                match self.config.protocol {
                    ProviderProtocol::OpenAiCompletions | ProviderProtocol::OpenAiResponses => {
                        let _ = openai_followup_messages_for_tool_results(
                            request,
                            &mut acc,
                            assistant_message.as_ref(),
                            calls,
                            results,
                        )?;
                    }
                    ProviderProtocol::AnthropicMessages => {
                        let _ = anthropic_followup_messages_for_tool_results(
                            request,
                            &mut acc,
                            assistant_message.as_ref(),
                            calls,
                            results,
                        )?;
                    }
                }
            }
        }
        Ok(acc)
    }

    /// D2：OpenAI chat completions 的批量回填（1 assistant + N tool），复用 `post_openai_json`。
    fn send_openai_tool_followup_batch_request(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        calls: &[ToolCall],
        results: &[ToolResult],
    ) -> Result<ProviderResponse, String> {
        let endpoint = format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        );
        provider_log(format!(
            "request:openai followup-sync-batch endpoint={} model={} calls={}",
            endpoint,
            request.model,
            calls.len()
        ));
        let messages = openai_followup_messages_for_tool_results(
            request,
            accumulated_messages,
            assistant_message,
            calls,
            results,
        )?;
        {
            let tool_call_ids = calls
                .iter()
                .map(|call| {
                    call.call_id
                        .clone()
                        .unwrap_or_else(|| "tool_call_local".to_string())
                })
                .collect::<Vec<_>>()
                .join(",");
            provider_log(format!(
                "request:openai followup-sync-batch tool_call_ids={} messages={}",
                tool_call_ids,
                messages.len(),
            ));
        }
        let body = with_openai_request_options_for_request(
            json!({
                "model": request.model,
                "messages": messages,
                "temperature": request.temperature,
                "max_tokens": request.max_output_tokens,
                "stream": false,
                "tool_choice": "auto",
                "tools": openai_tools_payload(tools)
            }),
            &self.config, request.observation.prompt_cache_key.as_deref(),
        );
        let body = apply_openai_tool_capability(body, tools, &self.config);
        let body = match request.structured_output() {
            Some(spec) => structured_output_wire::apply_structured_output_openai_completions(body, spec),
            None => body,
        };
        provider_log(format!(
            "request:openai followup-sync-batch body_preview={}",
            preview_json(&body, 1600)
        ));
        // 与 `send_openai_tool_followup_request` **同一** post 通道与解析尾巴。
        let payload = self.post_openai_json(&endpoint, &body, request.observation.prompt_cache_key.as_deref())?;
        let message = first_openai_message(&payload)?;
        parse_openai_sync_response(request, &payload, message, "openai followup-sync-batch")
    }

    /// D2：OpenAI Responses 的批量回填（chat 形态转录 → 请求边界转换），复用 `post_openai_json`。
    fn send_responses_tool_followup_batch_request(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        calls: &[ToolCall],
        results: &[ToolResult],
    ) -> Result<ProviderResponse, String> {
        let endpoint = self.responses_endpoint();
        provider_log(format!(
            "request:responses followup-sync-batch endpoint={} model={} calls={}",
            endpoint,
            request.model,
            calls.len()
        ));
        let messages = openai_followup_messages_for_tool_results(
            request,
            accumulated_messages,
            assistant_message,
            calls,
            results,
        )?;
        let mut conversion_request = request.clone();
        conversion_request.native_messages = messages;
        let body = build_responses_request_body(&conversion_request, tools, &self.config, false);
        provider_log(format!(
            "request:responses followup-sync-batch body_preview={}",
            preview_json(&body, 1600)
        ));
        let payload = self.post_openai_json(&endpoint, &body, request.observation.prompt_cache_key.as_deref())?;
        let parsed = parse_responses_output(&payload)?;
        if parsed.dropped_function_calls > 0 {
            provider_log(format!(
                "followup:responses dropped_function_calls={}",
                parsed.dropped_function_calls
            ));
        }
        let token_usage = parsed
            .token_usage
            .clone()
            .unwrap_or_else(|| estimate_token_usage(request, &parsed.output_text));
        provider_log_token_usage("responses followup-sync-batch", &token_usage);

        let assistant_message = responses_chat_assistant_message(&parsed);

        Ok(ProviderResponse {
            output_text: parsed.output_text.clone(),
            tool_calls: tool_calls_from_single(&parsed.tool_call),
            tool_call: parsed.tool_call,
            reasoning_content: parsed.reasoning_content.clone(),
            reasoning_content_value: parsed.reasoning_content_value.clone(),
            assistant_message: Some(assistant_message),
            provider_source: "provider_followup_sync".to_string(),
            provider_mode: "live".to_string(),
            fallback_reason: None,
            token_usage: Some(token_usage),
        })
    }

    /// D2：Anthropic 的批量回填（1 assistant 含全部 tool_use + 1 user 含 N 个 tool_result），
    /// 复用 `post_anthropic_json` 与既有解析尾巴。
    fn send_anthropic_tool_followup_batch_request(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        calls: &[ToolCall],
        results: &[ToolResult],
    ) -> Result<ProviderResponse, String> {
        let endpoint = format!("{}/messages", self.config.base_url.trim_end_matches('/'));
        provider_log(format!(
            "request:anthropic followup-sync-batch endpoint={} model={} calls={}",
            endpoint,
            request.model,
            calls.len()
        ));
        let messages = anthropic_followup_messages_for_tool_results(
            request,
            accumulated_messages,
            assistant_message,
            calls,
            results,
        )?;
        let body = with_anthropic_request_options(
            json!({
                "model": request.model,
                "system": anthropic_system_payload(&request.input),
                "messages": messages,
                "temperature": request.temperature,
                "max_tokens": request.max_output_tokens,
                "tools": anthropic_tools_payload(tools),
                "tool_choice": {
                    "type": "auto",
                    "disable_parallel_tool_use": true
                }
            }),
            &self.config,
        );
        let body = apply_anthropic_tool_capability(body, tools, &self.config);
        let body = match request.structured_output() {
            Some(spec) => structured_output_wire::apply_structured_output_anthropic(body, spec),
            None => body,
        };
        provider_log(format!(
            "request:anthropic followup-sync-batch messages={} body_preview={}",
            body.get("messages")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
            preview_json(&body, 1600)
        ));
        // 与 `send_anthropic_tool_followup_request` **同一** post 通道与解析尾巴。
        let payload = self.post_anthropic_json(&endpoint, &body, request.observation.prompt_cache_key.as_deref())?;

        let output_text = extract_anthropic_output_text(&payload).unwrap_or_default();
        let content = payload
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let reasoning_content = extract_anthropic_thinking_text(&content);
        let reasoning_content_value = extract_anthropic_thinking_value(&content);
        // D3b：多 `tool_use` 不再拒绝——整批上报，由运行时批执行消费（单值字段仍是首元素
        // 视图，D1a 不变量；N 个调用的回填形态见 D1b 批量构造器）。
        let tool_calls = extract_anthropic_tool_calls(&content);
        let tool_call = tool_calls.first().cloned();
        if output_text.trim().is_empty() && tool_call.is_none() {
            return Err("anthropic tool follow-up missing text or tool call".to_string());
        }
        let assistant_message = Some(anthropic_native_assistant_message(&content));

        Ok(ProviderResponse {
            output_text: output_text.clone(),
            tool_calls,
            tool_call,
            reasoning_content,
            reasoning_content_value,
            assistant_message,
            provider_source: "provider_followup_sync".to_string(),
            provider_mode: "live".to_string(),
            fallback_reason: None,
            token_usage: Some(
                extract_anthropic_usage(&payload)
                    .unwrap_or_else(|| estimate_token_usage(request, &output_text)),
            ),
        })
    }

    fn send_openai_tool_followup_request(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        tool_call: &ToolCall,
        tool_result: &ToolResult,
    ) -> Result<ProviderResponse, String> {
        let endpoint = format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        );
        provider_log(format!(
            "request:openai followup-sync endpoint={} model={} tool={}",
            endpoint, request.model, tool_call.name
        ));
        let messages = normalize_openai_messages(openai_messages_with_tool_result(
            request,
            accumulated_messages,
            assistant_message,
            tool_call,
            tool_result,
        ));
        {
            let tool_call_id = tool_call
                .call_id
                .clone()
                .unwrap_or_else(|| "tool_call_local".to_string());
            provider_log(format!(
                "request:openai followup-sync tool_call_id={} messages={}",
                tool_call_id,
                messages.len(),
            ));
        }
        let body = with_openai_request_options_for_request(
            json!({
                "model": request.model,
                "messages": messages,
                "temperature": request.temperature,
                "max_tokens": request.max_output_tokens,
                "stream": false,
                "tool_choice": "auto",
                "tools": openai_tools_payload(tools)
            }),
            &self.config, request.observation.prompt_cache_key.as_deref(),
        );
        let body = apply_openai_tool_capability(body, tools, &self.config);
        provider_log(format!(
            "request:openai followup-sync body_preview={}",
            preview_json(&body, 1600)
        ));
        let payload = self.post_openai_json(&endpoint, &body, request.observation.prompt_cache_key.as_deref())?;
        let message = first_openai_message(&payload)?;
        parse_openai_sync_response(request, &payload, message, "openai followup-sync")
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "沿用 provider tool followup 既有签名形状"
    )]
    fn send_openai_tool_followup_stream_request<F>(
        &self,
        guard: &ProviderStreamGuard<'_>,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        calls: &[ToolCall],
        results: &[ToolResult],
        on_delta: &mut F,
    ) -> Result<ProviderResponse, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        let endpoint = format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        );
        if calls.len() == 1 {
            provider_log(format!(
                "request:openai followup-stream endpoint={} model={} tool={}",
                endpoint, request.model, calls[0].name
            ));
        } else {
            provider_log(format!(
                "request:openai followup-stream endpoint={} model={} calls={}",
                endpoint,
                request.model,
                calls.len()
            ));
        }
        let messages = build_openai_followup_stream_messages(
            request,
            accumulated_messages,
            assistant_message,
            calls,
            results,
        )?;
        let tool_call_ids = calls
            .iter()
            .map(|call| {
                call.call_id
                    .clone()
                    .unwrap_or_else(|| "tool_call_local".to_string())
            })
            .collect::<Vec<_>>()
            .join(",");
        if calls.len() == 1 {
            provider_log(format!(
                "request:openai followup-stream tool_call_id={} messages={}",
                tool_call_ids,
                messages.len(),
            ));
        } else {
            provider_log(format!(
                "request:openai followup-stream tool_call_ids={} messages={}",
                tool_call_ids,
                messages.len(),
            ));
        }
        let body = with_openai_request_options_for_request(
            json!({
                "model": request.model,
                "messages": messages,
                "temperature": request.temperature,
                "max_tokens": request.max_output_tokens,
                "stream": true,
                "stream_options": {
                    "include_usage": true
                },
                "tool_choice": "auto",
                "tools": openai_tools_payload(tools)
            }),
            &self.config, request.observation.prompt_cache_key.as_deref(),
        );
        let body = apply_openai_tool_capability(body, tools, &self.config);
        provider_log(format!(
            "request:openai followup-stream body_preview={}",
            preview_json(&body, 1600)
        ));

        self.stream_openai_request(guard, &endpoint, &body, request, on_delta)
    }

    fn send_anthropic_tool_followup_request(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        tool_call: &ToolCall,
        tool_result: &ToolResult,
    ) -> Result<ProviderResponse, String> {
        let endpoint = format!("{}/messages", self.config.base_url.trim_end_matches('/'));
        provider_log(format!(
            "request:anthropic followup-sync endpoint={} model={} tool={}",
            endpoint, request.model, tool_call.name
        ));
        let body = with_anthropic_request_options(
            json!({
                "model": request.model,
                "system": anthropic_system_payload(&request.input),
                "messages": anthropic_messages_with_tool_result(request, accumulated_messages, assistant_message, tool_call, tool_result),
                "temperature": request.temperature,
                "max_tokens": request.max_output_tokens,
                "tools": anthropic_tools_payload(tools),
                "tool_choice": {
                    "type": "auto",
                    "disable_parallel_tool_use": true
                }
            }),
            &self.config,
        );
        let body = apply_anthropic_tool_capability(body, tools, &self.config);
        provider_log(format!(
            "request:anthropic followup-sync messages={} body_preview={}",
            body.get("messages")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
            preview_json(&body, 1600)
        ));
        let payload = self.post_anthropic_json(&endpoint, &body, request.observation.prompt_cache_key.as_deref())?;

        let output_text = extract_anthropic_output_text(&payload).unwrap_or_default();
        let content = payload
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let reasoning_content = extract_anthropic_thinking_text(&content);
        let reasoning_content_value = extract_anthropic_thinking_value(&content);
        // D3b：多 `tool_use` 不再拒绝——整批上报，由运行时批执行消费（单值字段仍是首元素
        // 视图，D1a 不变量；N 个调用的回填形态见 D1b 批量构造器）。
        let tool_calls = extract_anthropic_tool_calls(&content);
        let tool_call = tool_calls.first().cloned();
        if output_text.trim().is_empty() && tool_call.is_none() {
            return Err("anthropic tool follow-up missing text or tool call".to_string());
        }
        let assistant_message = Some(anthropic_native_assistant_message(&content));

        Ok(ProviderResponse {
            output_text: output_text.clone(),
            tool_calls,
            tool_call,
            reasoning_content,
            reasoning_content_value,
            assistant_message,
            provider_source: "provider_followup_sync".to_string(),
            provider_mode: "live".to_string(),
            fallback_reason: None,
            token_usage: Some(
                extract_anthropic_usage(&payload)
                    .unwrap_or_else(|| estimate_token_usage(request, &output_text)),
            ),
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "沿用 provider tool followup 既有签名形状"
    )]
    fn send_anthropic_tool_followup_stream_request<F>(
        &self,
        guard: &ProviderStreamGuard<'_>,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        calls: &[ToolCall],
        results: &[ToolResult],
        on_delta: &mut F,
    ) -> Result<ProviderResponse, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        let endpoint = format!("{}/messages", self.config.base_url.trim_end_matches('/'));
        if calls.len() == 1 {
            provider_log(format!(
                "request:anthropic followup-stream endpoint={} model={} tool={}",
                endpoint, request.model, calls[0].name
            ));
        } else {
            provider_log(format!(
                "request:anthropic followup-stream endpoint={} model={} calls={}",
                endpoint,
                request.model,
                calls.len()
            ));
        }
        let messages = if calls.len() == 1 && results.len() == 1 {
            anthropic_messages_with_tool_result(
                request,
                accumulated_messages,
                assistant_message,
                &calls[0],
                &results[0],
            )
        } else {
            anthropic_followup_messages_for_tool_results(
                request,
                accumulated_messages,
                assistant_message,
                calls,
                results,
            )?
        };
        let body = with_anthropic_request_options(
            json!({
                "model": request.model,
                "system": anthropic_system_payload(&request.input),
                "messages": messages,
                "temperature": request.temperature,
                "max_tokens": request.max_output_tokens,
                "stream": true,
                "tools": anthropic_tools_payload(tools),
                "tool_choice": {
                    "type": "auto",
                    "disable_parallel_tool_use": true
                }
            }),
            &self.config,
        );
        let body = apply_anthropic_tool_capability(body, tools, &self.config);
        provider_log(format!(
            "request:anthropic followup-stream messages={} body_preview={}",
            body.get("messages")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
            preview_json(&body, 1600)
        ));

        self.stream_anthropic_request(guard, &endpoint, &body, request, on_delta)
    }

    // ------------------------------------------------------------------
    // Responses API（protocol = openai-responses）四路分发实现。
    // assistant_message 统一产出 chat 形态（架构裁决 R1）；请求边界做
    // chat→responses 转换；鉴权沿用 Bearer（post_openai_*）。
    // ------------------------------------------------------------------

    fn responses_endpoint(&self) -> String {
        format!("{}/responses", self.config.base_url.trim_end_matches('/'))
    }

    fn send_responses_tool_decision_request(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
    ) -> Result<ProviderDecision, String> {
        let endpoint = self.responses_endpoint();
        provider_log(format!(
            "request:responses decision endpoint={} model={}",
            endpoint, request.model
        ));
        let body = build_responses_request_body(request, tools, &self.config, false);
        provider_log(format!(
            "request:responses decision body_preview={}",
            preview_json(&body, 1200)
        ));
        let payload = self.post_openai_json(&endpoint, &body, request.observation.prompt_cache_key.as_deref())?;
        let parsed = parse_responses_output(&payload)?;
        if parsed.dropped_function_calls > 0 {
            provider_log(format!(
                "decision:responses dropped_function_calls={}",
                parsed.dropped_function_calls
            ));
        }
        let token_usage = parsed
            .token_usage
            .clone()
            .unwrap_or_else(|| estimate_token_usage(request, &parsed.output_text));
        provider_log_token_usage("responses decision", &token_usage);

        Ok(ProviderDecision {
            output_text: parsed.output_text.clone(),
            tool_calls: tool_calls_from_single(&parsed.tool_call),
            tool_call: parsed.tool_call.clone(),
            reasoning_content: parsed.reasoning_content.clone(),
            reasoning_content_value: parsed.reasoning_content_value.clone(),
            assistant_message: Some(responses_chat_assistant_message(&parsed)),
            provider_source: "provider_decision".to_string(),
            provider_mode: "live".to_string(),
            fallback_reason: None,
            token_usage: Some(token_usage),
            served_model: None,
        })
    }

    fn send_responses_tool_decision_stream_request<F>(
        &self,
        guard: &ProviderStreamGuard<'_>,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        on_delta: &mut F,
    ) -> Result<ProviderDecision, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        let endpoint = self.responses_endpoint();
        provider_log(format!(
            "request:responses decision-stream endpoint={} model={}",
            endpoint, request.model
        ));
        let body = build_responses_request_body(request, tools, &self.config, true);
        provider_log(format!(
            "request:responses decision-stream body_preview={}",
            preview_json(&body, 1200)
        ));

        let response = self.post_openai_stream_response(&endpoint, &body, request.observation.prompt_cache_key.as_deref())?;
        let message = collect_responses_sse_message_from_response(
            response,
            Instant::now(),
            &endpoint,
            on_delta,
            guard,
        )?;
        finalize_responses_stream_message(message, "decision", request).map(
            |(output_text, tool_call, reasoning_content, reasoning_content_value, token_usage)| {
                let assistant_message = match tool_call.as_ref() {
                    Some(call) => provider_native_assistant_tool_call_message_with_reasoning_value(
                        text_if_present(&output_text),
                        reasoning_content_value.as_ref(),
                        call,
                    ),
                    None => provider_native_assistant_message_with_reasoning_value(
                        &output_text,
                        reasoning_content_value.as_ref(),
                    ),
                };
                ProviderDecision {
                    output_text,
                    tool_calls: tool_calls_from_single(&tool_call),
                    tool_call,
                    reasoning_content,
                    reasoning_content_value,
                    assistant_message: Some(assistant_message),
                    provider_source: "provider_decision_stream".to_string(),
                    provider_mode: "live".to_string(),
                    fallback_reason: None,
                    token_usage: Some(token_usage),
                    served_model: None,
                }
            },
        )
    }

    fn send_responses_tool_followup_request(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        tool_call: &ToolCall,
        tool_result: &ToolResult,
    ) -> Result<ProviderResponse, String> {
        let endpoint = self.responses_endpoint();
        provider_log(format!(
            "request:responses followup-sync endpoint={} model={} tool={}",
            endpoint, request.model, tool_call.name
        ));
        // 与 completions 相同的 chat 形态中枢：累积转录 + assistant + tool result，
        // 转换到 Responses input 只发生在请求边界（build_responses_request_body）。
        let messages = openai_messages_with_tool_result(
            request,
            accumulated_messages,
            assistant_message,
            tool_call,
            tool_result,
        );
        {
            let call_id = tool_call
                .call_id
                .clone()
                .unwrap_or_else(|| "tool_call_local".to_string());
            provider_log(format!(
                "request:responses followup-sync tool_call_id={} messages={}",
                call_id,
                messages.len(),
            ));
        }
        let mut conversion_request = request.clone();
        conversion_request.native_messages = messages;
        let body = build_responses_request_body(&conversion_request, tools, &self.config, false);
        provider_log(format!(
            "request:responses followup-sync body_preview={}",
            preview_json(&body, 1600)
        ));
        let payload = self.post_openai_json(&endpoint, &body, request.observation.prompt_cache_key.as_deref())?;
        let parsed = parse_responses_output(&payload)?;
        if parsed.dropped_function_calls > 0 {
            provider_log(format!(
                "followup:responses dropped_function_calls={}",
                parsed.dropped_function_calls
            ));
        }
        let token_usage = parsed
            .token_usage
            .clone()
            .unwrap_or_else(|| estimate_token_usage(request, &parsed.output_text));
        provider_log_token_usage("responses followup-sync", &token_usage);

        let assistant_message = responses_chat_assistant_message(&parsed);

        Ok(ProviderResponse {
            output_text: parsed.output_text.clone(),
            tool_calls: tool_calls_from_single(&parsed.tool_call),
            tool_call: parsed.tool_call,
            reasoning_content: parsed.reasoning_content.clone(),
            reasoning_content_value: parsed.reasoning_content_value.clone(),
            assistant_message: Some(assistant_message),
            provider_source: "provider_followup_sync".to_string(),
            provider_mode: "live".to_string(),
            fallback_reason: None,
            token_usage: Some(token_usage),
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "沿用 provider tool followup 既有签名形状"
    )]
    fn send_responses_tool_followup_stream_request<F>(
        &self,
        guard: &ProviderStreamGuard<'_>,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        calls: &[ToolCall],
        results: &[ToolResult],
        on_delta: &mut F,
    ) -> Result<ProviderResponse, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        let endpoint = self.responses_endpoint();
        if calls.len() == 1 {
            provider_log(format!(
                "request:responses followup-stream endpoint={} model={} tool={}",
                endpoint, request.model, calls[0].name
            ));
        } else {
            provider_log(format!(
                "request:responses followup-stream endpoint={} model={} calls={}",
                endpoint,
                request.model,
                calls.len()
            ));
        }
        let messages = build_openai_followup_stream_messages(
            request,
            accumulated_messages,
            assistant_message,
            calls,
            results,
        )?;
        let mut conversion_request = request.clone();
        conversion_request.native_messages = messages;
        let body = build_responses_request_body(&conversion_request, tools, &self.config, true);

        let response = self.post_openai_stream_response(&endpoint, &body, request.observation.prompt_cache_key.as_deref())?;
        let message = collect_responses_sse_message_from_response(
            response,
            Instant::now(),
            &endpoint,
            on_delta,
            guard,
        )?;
        finalize_responses_stream_message(message, "followup", request).map(
            |(output_text, tool_call, reasoning_content, reasoning_content_value, token_usage)| {
                let tool_calls = tool_calls_from_single(&tool_call);
                let assistant_message = build_openai_stream_assistant_message(
                    &output_text,
                    reasoning_content_value.as_ref(),
                    tool_call.as_ref(),
                    &tool_calls,
                );
                ProviderResponse {
                    output_text,
                    tool_calls,
                    tool_call,
                    reasoning_content,
                    reasoning_content_value,
                    assistant_message: Some(assistant_message),
                    provider_source: "provider_followup_stream".to_string(),
                    provider_mode: "live".to_string(),
                    fallback_reason: None,
                    token_usage: Some(token_usage),
                }
            },
        )
    }

    fn stream_openai_request<F>(
        &self,
        guard: &ProviderStreamGuard<'_>,
        endpoint: &str,
        body: &Value,
        request: &ProviderRequest,
        on_delta: &mut F,
    ) -> Result<ProviderResponse, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        let response = self.post_openai_stream_response(endpoint, body, request.observation.prompt_cache_key.as_deref())?;
        let message =
            collect_openai_sse_message_from_response(
                response,
                Instant::now(),
                endpoint,
                on_delta,
                guard,
            )?;
        let output_text = message.output_text.clone();
        let token_usage = message
            .token_usage
            .clone()
            .unwrap_or_else(|| estimate_token_usage(request, &output_text));
        provider_log_token_usage("openai followup-stream", &token_usage);
        let assistant_message = Some(build_openai_stream_assistant_message(
            &output_text,
            message.reasoning_content_value.as_ref(),
            message.tool_call.as_ref(),
            &message.tool_calls,
        ));

        Ok(ProviderResponse {
            output_text,
            // D3b：流式响应里的**整批**调用全量上报（单值仍是首元素视图）。
            tool_calls: message.tool_calls.clone(),
            tool_call: message.tool_call,
            reasoning_content: message.reasoning_content.clone(),
            reasoning_content_value: message.reasoning_content_value,
            assistant_message,
            provider_source: "provider_followup_stream".to_string(),
            provider_mode: "live".to_string(),
            fallback_reason: None,
            token_usage: Some(token_usage),
        })
    }

    fn post_openai_stream_response(
        &self,
        endpoint: &str,
        body: &Value,
        prompt_cache_key: Option<&str>,
    ) -> Result<reqwest::Response, String> {
        // PA-171 C3-P1：冷却期在发送前短路（0 次 HTTP）。
        self.ensure_not_cooling()?;
        // F7：15s 建连预算 + 180s **读空闲**预算；不设总 deadline，长推理流不再被 180s 截断。
        let client = build_streaming_http_client(
            Duration::from_secs(15),
            Duration::from_secs(180),
            endpoint,
        )?;
        let started_at = Instant::now();

        let request = client.post(endpoint).bearer_auth(
            self.config
                .api_key
                .as_deref()
                .ok_or_else(|| "provider 缺少 API Key".to_string())?,
        );
        // Wave-4 C3：outbound 级联注入 traceparent 与会话亲和路由头。
        let request = wire_format::attach_prompt_cache_headers(
            pony_observability::otel::with_current_traceparent(request),
            &self.config,
            prompt_cache_key,
        );
        // B1795506800002：请求体字节闸门（0 HTTP Fail-Closed）。序列化一次并复用，
        // 与 `.json(body)` 逐字节等价；超限则在此返回，不发任何网络包。
        let request_body_bytes = serialize_request_body_with_size_gate(body)?;
        let response = http_client::send_request_cancellable(
            request,
            request_body_bytes,
            started_at,
            "调用 provider 流式接口失败",
        )?;

        let status = response.status();
        if !status.is_success() {
            // PA-171 C3-P1：`Retry-After` 在 `text()` 之前读取。
            let retry_after = response_retry_after_header(&response);
            let text = http_client::read_response_text_cancellable(
                response,
                started_at,
                "读取 provider 流式返回失败",
            )?;

            let mut error = provider_status_error(
                status,
                started_at.elapsed().as_millis(),
                &text,
                retry_after.as_deref(),
            );
            // L3-B ADVISORY：冷却登记成功 ⇒ 打标；重试编排见标记即**全 scope** 立即 Abort
            // （不 sleep、不再发 HTTP），保证「冷却期内 0 次 HTTP」。
            if self.enter_cooldown(&error) {
                error = crate::retry::append_cooldown_active_marker(&error);
            }
            return Err(error);
        }

        Ok(response)
    }

    fn post_anthropic_stream_response(
        &self,
        endpoint: &str,
        body: &Value,
        prompt_cache_key: Option<&str>,
    ) -> Result<reqwest::Response, String> {
        // PA-171 C3-P1：冷却期在发送前短路（0 次 HTTP）。
        self.ensure_not_cooling()?;
        // F7：15s 建连预算 + 180s **读空闲**预算；不设总 deadline，长推理流不再被 180s 截断。
        let client = build_streaming_http_client(
            Duration::from_secs(15),
            Duration::from_secs(180),
            endpoint,
        )?;
        let started_at = Instant::now();

        let api_key = self
            .config
            .api_key
            .as_deref()
            .ok_or_else(|| "provider 缺少 API Key".to_string())?;

        let mut request = client.post(endpoint);
        match resolve_anthropic_auth_type(&self.config) {
            ProviderAuthType::Bearer => {
                request = request.bearer_auth(api_key);
            }
            ProviderAuthType::XApiKey | ProviderAuthType::Auto => {
                request = request
                    .header("x-api-key", api_key)
                    .header("anthropic-version", "2023-06-01");
            }
        }
        // Wave-4 C3：outbound 级联注入 traceparent 与会话亲和路由头。
        let request = wire_format::attach_prompt_cache_headers(
            pony_observability::otel::with_current_traceparent(request),
            &self.config,
            prompt_cache_key,
        );
        // B1795506800002：请求体字节闸门（0 HTTP Fail-Closed）。序列化一次并复用，
        // 与 `.json(body)` 逐字节等价；超限则在此返回，不发任何网络包。
        let request_body_bytes = serialize_request_body_with_size_gate(body)?;
        let response = http_client::send_request_cancellable(
            request,
            request_body_bytes,
            started_at,
            "调用 provider 流式接口失败",
        )?;

        let status = response.status();
        if !status.is_success() {
            // PA-171 C3-P1：`Retry-After` 在 `text()` 之前读取。
            let retry_after = response_retry_after_header(&response);
            let text = http_client::read_response_text_cancellable(
                response,
                started_at,
                "读取 provider 流式返回失败",
            )?;

            let mut error = provider_status_error(
                status,
                started_at.elapsed().as_millis(),
                &text,
                retry_after.as_deref(),
            );
            // L3-B ADVISORY：冷却登记成功 ⇒ 打标；重试编排见标记即**全 scope** 立即 Abort
            // （不 sleep、不再发 HTTP），保证「冷却期内 0 次 HTTP」。
            if self.enter_cooldown(&error) {
                error = crate::retry::append_cooldown_active_marker(&error);
            }
            return Err(error);
        }

        Ok(response)
    }

    fn stream_anthropic_request<F>(
        &self,
        guard: &ProviderStreamGuard<'_>,
        endpoint: &str,
        body: &Value,
        request: &ProviderRequest,
        on_delta: &mut F,
    ) -> Result<ProviderResponse, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        let started_at = Instant::now();
        let response = self.post_anthropic_stream_response(endpoint, body, request.observation.prompt_cache_key.as_deref())?;
        let message =
            collect_anthropic_sse_message_from_response(
                response,
                started_at,
                endpoint,
                on_delta,
                guard,
            )?;

        let output_text = message.output_text;
        let reasoning_content = message.reasoning_content;
        let reasoning_content_value = message.reasoning_content_value;
        let tool_call = message.tool_call;

        if output_text.trim().is_empty() && tool_call.is_none() {
            return Err("anthropic stream follow-up missing text or tool call".to_string());
        }

        let assistant_message = match tool_call.as_ref() {
            Some(tool_call) => Some(provider_native_assistant_tool_call_message_for_protocol(
                &ProviderProtocol::AnthropicMessages,
                text_if_present(&output_text),
                reasoning_content_value.as_ref(),
                tool_call,
            )),
            None => Some(anthropic_native_assistant_message_from_parts(
                &output_text,
                reasoning_content_value.as_ref(),
            )),
        };

        Ok(ProviderResponse {
            output_text: output_text.clone(),
            tool_calls: tool_calls_from_single(&tool_call),
            tool_call,
            reasoning_content,
            reasoning_content_value,
            assistant_message,
            provider_source: "provider_followup_stream".to_string(),
            provider_mode: "live".to_string(),
            fallback_reason: None,
            token_usage: Some(
                message
                    .token_usage
                    .unwrap_or_else(|| estimate_token_usage(request, &output_text)),
            ),
        })
    }

    fn send_openai_tool_decision_request(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
    ) -> Result<ProviderDecision, String> {
        let endpoint = format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        );
        provider_log(format!(
            "request:openai decision endpoint={} model={} safe_tools={}",
            endpoint,
            request.model,
            provider_tool_contract_views(tools)
                .iter()
                .map(|tool| openai_safe_tool_name(&tool.name))
                .collect::<Vec<_>>()
                .join(",")
        ));
        let messages = normalize_openai_messages(openai_request_messages(request));
        let body = with_openai_request_options_for_request(
            json!({
                "model": request.model,
                "messages": messages,
                "temperature": request.temperature,
                "max_tokens": request.max_output_tokens,
                "stream": false,
                "tool_choice": "auto",
                "tools": openai_tools_payload(tools)
            }),
            &self.config, request.observation.prompt_cache_key.as_deref(),
        );
        let body = apply_openai_tool_capability(body, tools, &self.config);
        let body = structured_output_wire::apply_if_requested_openai(body, request);
        provider_log(format!(
            "request:openai decision messages={} body_chars={} body_preview={}",
            request
                .input
                .iter()
                .map(|message| format!("{:?}:{}", message.role, preview_text(&message.content, 48)))
                .collect::<Vec<_>>()
                .join(" | "),
            body.to_string().chars().count(),
            preview_json(&body, 900)
        ));
        let payload = self.post_openai_json(&endpoint, &body, request.observation.prompt_cache_key.as_deref())?;
        let message = first_openai_message(&payload)?;
        parse_openai_sync_decision(request, &payload, message)
    }

    fn send_openai_tool_decision_stream_request<F>(
        &self,
        guard: &ProviderStreamGuard<'_>,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        on_delta: &mut F,
    ) -> Result<ProviderDecision, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        let endpoint = format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        );
        provider_log(format!(
            "request:openai decision-stream endpoint={} model={} safe_tools={}",
            endpoint,
            request.model,
            provider_tool_contract_views(tools)
                .iter()
                .map(|tool| openai_safe_tool_name(&tool.name))
                .collect::<Vec<_>>()
                .join(",")
        ));
        let messages = normalize_openai_messages(openai_request_messages(request));
        let body = with_openai_request_options_for_request(
            json!({
                "model": request.model,
                "messages": messages,
                "temperature": request.temperature,
                "max_tokens": request.max_output_tokens,
                "stream": true,
                "stream_options": {
                    "include_usage": true
                },
                "tool_choice": "auto",
                "tools": openai_tools_payload(tools)
            }),
            &self.config, request.observation.prompt_cache_key.as_deref(),
        );
        let body = apply_openai_tool_capability(body, tools, &self.config);
        let body = structured_output_wire::apply_if_requested_openai(body, request);
        provider_log(format!(
            "request:openai decision-stream messages={} body_chars={} body_preview={}",
            request
                .input
                .iter()
                .map(|message| format!("{:?}:{}", message.role, preview_text(&message.content, 48)))
                .collect::<Vec<_>>()
                .join(" | "),
            body.to_string().chars().count(),
            preview_json(&body, 900)
        ));

        let response = self.post_openai_stream_response(&endpoint, &body, request.observation.prompt_cache_key.as_deref())?;
        let message = collect_openai_sse_message_from_response(
            response,
            Instant::now(),
            &endpoint,
            on_delta,
            guard,
        )?;
        let output_text = message.output_text.clone();
        let tool_call = message.tool_call.clone();
        // D3b：决策流也可能一次携带多个 `tool_calls`（并行调用），整批上报给运行时批执行。
        let tool_calls = message.tool_calls.clone();
        if let Some(ref tc) = tool_call {
            provider_log(format!(
                "decision:stream-tool-call name={} call_id={} batch={}",
                tc.name,
                tc.call_id.as_deref().unwrap_or("(none)"),
                tool_calls.len()
            ));
        }
        if output_text.trim().is_empty() && tool_call.is_none() {
            return Err("openai streamed decision missing text or tool call".to_string());
        }
        let token_usage = message
            .token_usage
            .clone()
            .unwrap_or_else(|| estimate_token_usage(request, &output_text));
        provider_log_token_usage("openai decision-stream", &token_usage);

        let assistant_message = Some(build_openai_stream_assistant_message(
            &output_text,
            message.reasoning_content_value.as_ref(),
            tool_call.as_ref(),
            &tool_calls,
        ));

        Ok(ProviderDecision {
            output_text,
            tool_calls,
            tool_call,
            reasoning_content: message.reasoning_content,
            reasoning_content_value: message.reasoning_content_value,
            assistant_message,
            provider_source: "provider_decision_stream".to_string(),
            provider_mode: "live".to_string(),
            fallback_reason: None,
            token_usage: Some(token_usage),
            served_model: None,
        })
    }

    fn send_anthropic_tool_decision_request(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
    ) -> Result<ProviderDecision, String> {
        let endpoint = format!("{}/messages", self.config.base_url.trim_end_matches('/'));
        provider_log(format!(
            "request:anthropic decision endpoint={} model={} tools={}",
            endpoint,
            request.model,
            tools
                .iter()
                .map(|tool| tool.name)
                .collect::<Vec<_>>()
                .join(",")
        ));
        let body = with_anthropic_request_options(
            json!({
                "model": request.model,
                "system": anthropic_system_payload(&request.input),
                "messages": anthropic_conversation_messages(request),
                "temperature": request.temperature,
                "max_tokens": request.max_output_tokens,
                "tools": anthropic_tools_payload(tools),
                "tool_choice": {
                    "type": "auto",
                    "disable_parallel_tool_use": true
                }
            }),
            &self.config,
        );
        let body = apply_anthropic_tool_capability(body, tools, &self.config);
        let body = structured_output_wire::apply_if_requested_anthropic(body, request);
        provider_log(format!(
            "request:anthropic decision messages={} body_chars={} body_preview={}",
            request
                .input
                .iter()
                .map(|message| format!("{:?}:{}", message.role, preview_text(&message.content, 48)))
                .collect::<Vec<_>>()
                .join(" | "),
            body.to_string().chars().count(),
            preview_json(&body, 900)
        ));
        let payload = self.post_anthropic_json(&endpoint, &body, request.observation.prompt_cache_key.as_deref())?;
        let content = payload
            .get("content")
            .and_then(Value::as_array)
            .ok_or_else(|| "anthropic 返回中缺少 content".to_string())?;

        let output_text = extract_anthropic_text_blocks(content);
        let reasoning_content = extract_anthropic_thinking_text(content);
        let reasoning_content_value = extract_anthropic_thinking_value(content);
        // D3b：多 `tool_use` 不再拒绝（批量执行已落地）——整批上报，单值是首元素视图。
        Ok(ProviderDecision {
            output_text: output_text.clone(),
            tool_calls: extract_anthropic_tool_calls(content),
            tool_call: extract_anthropic_tool_call(content),
            reasoning_content,
            reasoning_content_value,
            assistant_message: Some(anthropic_native_assistant_message(content)),
            provider_source: "provider_decision".to_string(),
            provider_mode: "live".to_string(),
            fallback_reason: None,
            token_usage: Some(
                extract_anthropic_usage(&payload)
                    .unwrap_or_else(|| estimate_token_usage(request, &output_text)),
            ),
            served_model: None,
        })
    }

    /// PA-174 B2：`post_openai_json` 的收口包装——真实失败逐次记录（合成预算错误除外），
    /// 预算耗尽时由 [`Self::budget_exhausted_error`] 交付最后一次真实错误。
    fn post_openai_json(&self, endpoint: &str, body: &Value, prompt_cache_key: Option<&str>) -> Result<Value, String> {
        let result = self.post_openai_json_impl(endpoint, body, prompt_cache_key);
        if let Err(error) = &result {
            self.record_provider_error(error);
        }
        result
    }

    fn post_openai_json_impl(&self, endpoint: &str, body: &Value, prompt_cache_key: Option<&str>) -> Result<Value, String> {
        // PA-171 C3-P1：冷却期在发送前短路（0 次 HTTP）。
        self.ensure_not_cooling()?;
        // PA-172 §2.1/§3.3：单次 attempt 总超时配置化（默认 45s，与基线逐字节等价）；
        // 换手候选再按**逐 attempt deadline** 收紧（剩余为 0 ⇒ 立即 Abort，0 次 HTTP）。
        let attempt_timeout_ms = self.effective_attempt_timeout_ms();
        if attempt_timeout_ms == 0 {
            return Err(self.budget_exhausted_error());
        }
        let client = build_http_client(Duration::from_millis(attempt_timeout_ms), endpoint)?;
        let started_at = Instant::now();

        let request = client.post(endpoint).bearer_auth(
            self.config
                .api_key
                .as_deref()
                .ok_or_else(|| "provider 缺少 API Key".to_string())?,
        );
        // Wave-4 C3：outbound 级联注入 traceparent 与会话亲和路由头。
        let request = wire_format::attach_prompt_cache_headers(
            pony_observability::otel::with_current_traceparent(request),
            &self.config,
            prompt_cache_key,
        );
        // B1795506800002：请求体字节闸门（0 HTTP Fail-Closed）。序列化一次并复用，
        // 与 `.json(body)` 逐字节等价；超限则在此返回，不发任何网络包。
        let request_body_bytes = serialize_request_body_with_size_gate(body)?;
        let response = http_client::send_request_cancellable(
            request,
            request_body_bytes,
            started_at,
            "调用 provider 失败",
        )?;

        let status = response.status();
        // PA-171 C3-P1：`Retry-After` 在 `text()` 之前读取。
        let retry_after = response_retry_after_header(&response);
        let text = http_client::read_response_text_cancellable(
            response,
            started_at,
            "读取 provider 返回失败",
        )?;

        if !status.is_success() {
            let mut error = provider_status_error(
                status,
                started_at.elapsed().as_millis(),
                &text,
                retry_after.as_deref(),
            );
            // L3-B ADVISORY：冷却登记成功 ⇒ 打标；重试编排见标记即**全 scope** 立即 Abort
            // （不 sleep、不再发 HTTP），保证「冷却期内 0 次 HTTP」。
            if self.enter_cooldown(&error) {
                error = crate::retry::append_cooldown_active_marker(&error);
            }
            return Err(error);
        }

        serde_json::from_str::<Value>(&text).map_err(|error| {
            format!(
                "解析 provider 返回失败：{}；耗时={}ms；原始响应：{}",
                error,
                started_at.elapsed().as_millis(),
                text
            )
        })
    }

    /// PA-174 B2：`post_anthropic_json` 的收口包装——真实失败逐次记录（合成预算错误除外），
    /// 预算耗尽时由 [`Self::budget_exhausted_error`] 交付最后一次真实错误。
    fn post_anthropic_json(&self, endpoint: &str, body: &Value, prompt_cache_key: Option<&str>) -> Result<Value, String> {
        let result = self.post_anthropic_json_impl(endpoint, body, prompt_cache_key);
        if let Err(error) = &result {
            self.record_provider_error(error);
        }
        result
    }

    fn post_anthropic_json_impl(&self, endpoint: &str, body: &Value, prompt_cache_key: Option<&str>) -> Result<Value, String> {
        // PA-171 C3-P1：冷却期在发送前短路（0 次 HTTP）。
        self.ensure_not_cooling()?;
        // PA-172 §2.1/§3.3：单次 attempt 总超时配置化（默认 45s，与基线逐字节等价）；
        // 换手候选再按**逐 attempt deadline** 收紧（剩余为 0 ⇒ 立即 Abort，0 次 HTTP）。
        let attempt_timeout_ms = self.effective_attempt_timeout_ms();
        if attempt_timeout_ms == 0 {
            return Err(self.budget_exhausted_error());
        }
        let client = build_http_client(Duration::from_millis(attempt_timeout_ms), endpoint)?;
        let started_at = Instant::now();

        let api_key = self
            .config
            .api_key
            .as_deref()
            .ok_or_else(|| "provider 缺少 API Key".to_string())?;

        let mut request = client.post(endpoint);
        match resolve_anthropic_auth_type(&self.config) {
            ProviderAuthType::Bearer => {
                request = request.bearer_auth(api_key);
            }
            ProviderAuthType::XApiKey | ProviderAuthType::Auto => {
                request = request
                    .header("x-api-key", api_key)
                    .header("anthropic-version", "2023-06-01");
            }
        }
        // Wave-4 C3：outbound 级联注入 traceparent 与会话亲和路由头。
        let request = wire_format::attach_prompt_cache_headers(
            pony_observability::otel::with_current_traceparent(request),
            &self.config,
            prompt_cache_key,
        );
        // B1795506800002：请求体字节闸门（0 HTTP Fail-Closed）。序列化一次并复用，
        // 与 `.json(body)` 逐字节等价；超限则在此返回，不发任何网络包。
        let request_body_bytes = serialize_request_body_with_size_gate(body)?;
        let response = http_client::send_request_cancellable(
            request,
            request_body_bytes,
            started_at,
            "调用 provider 失败",
        )?;

        let status = response.status();
        // PA-171 C3-P1：`Retry-After` 在 `text()` 之前读取。
        let retry_after = response_retry_after_header(&response);
        let text = http_client::read_response_text_cancellable(
            response,
            started_at,
            "读取 provider 返回失败",
        )?;

        if !status.is_success() {
            let mut error = provider_status_error(
                status,
                started_at.elapsed().as_millis(),
                &text,
                retry_after.as_deref(),
            );
            // L3-B ADVISORY：冷却登记成功 ⇒ 打标；重试编排见标记即**全 scope** 立即 Abort
            // （不 sleep、不再发 HTTP），保证「冷却期内 0 次 HTTP」。
            if self.enter_cooldown(&error) {
                error = crate::retry::append_cooldown_active_marker(&error);
            }
            return Err(error);
        }

        serde_json::from_str::<Value>(&text).map_err(|error| {
            format!(
                "解析 provider 返回失败：{}；耗时={}ms；原始响应：{}",
                error,
                started_at.elapsed().as_millis(),
                text
            )
        })
    }
}

/// Responses 决策/跟进结果 → chat 形态 assistant 消息（R1：存储中枢统一 chat 形态）。
fn responses_chat_assistant_message(parsed: &responses_api::ResponsesSyncOutput) -> Value {
    match parsed.tool_call.as_ref() {
        Some(tool_call) => provider_native_assistant_tool_call_message_with_reasoning_value(
            text_if_present(&parsed.output_text),
            parsed.reasoning_content_value.as_ref(),
            tool_call,
        ),
        None => provider_native_assistant_message_with_reasoning_value(
            &parsed.output_text,
            parsed.reasoning_content_value.as_ref(),
        ),
    }
}

type FinalizedResponsesStream = (
    String,
    Option<ToolCall>,
    Option<String>,
    Option<Value>,
    TokenUsage,
);

/// 流式消息收口：终态校验（无文本且无 tool_call 报错）、usage 兜底估算。
fn finalize_responses_stream_message(
    message: responses_api::ResponsesStreamMessage,
    label: &str,
    request: &ProviderRequest,
) -> Result<FinalizedResponsesStream, String> {
    let responses_api::ResponsesStreamMessage {
        output_text,
        tool_call,
        reasoning_content,
        reasoning_content_value,
        token_usage,
        dropped_function_calls,
    } = message;

    if let Some(call) = tool_call.as_ref() {
        provider_log(format!(
            "{}:responses-stream-tool-call name={} call_id={}",
            label,
            call.name,
            call.call_id.as_deref().unwrap_or("(none)")
        ));
    }
    if dropped_function_calls > 0 {
        provider_log(format!(
            "{label}:responses-stream dropped_function_calls={dropped_function_calls}"
        ));
    }
    if output_text.trim().is_empty() && tool_call.is_none() {
        return Err(format!(
            "responses streamed {label} missing text or tool call"
        ));
    }
    let token_usage = token_usage.unwrap_or_else(|| estimate_token_usage(request, &output_text));
    provider_log_token_usage("responses stream", &token_usage);

    Ok((
        output_text,
        tool_call,
        reasoning_content,
        reasoning_content_value,
        token_usage,
    ))
}

impl ProviderClient for ProviderManager {
    fn requested_name(&self) -> &str {
        self.requested_name()
    }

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
        self.decide_with_tools_stream_bounded(guard, request, tools, on_delta)
    }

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
        self.continue_with_tool_result_stream_bounded(
            guard,
            request,
            tools,
            accumulated_messages,
            assistant_message,
            tool_call,
            tool_result,
            on_delta,
        )
    }

    fn name(&self) -> &str {
        self.name()
    }

    fn model(&self) -> &str {
        self.model()
    }

    fn protocol_label(&self) -> &'static str {
        self.protocol_label()
    }

    fn protocol(&self) -> &ProviderProtocol {
        self.protocol()
    }

    fn temperature(&self) -> f32 {
        self.temperature()
    }

    fn max_output_tokens(&self) -> u32 {
        self.max_output_tokens()
    }

    fn decide_with_tools(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
    ) -> Result<ProviderDecision, String> {
        ProviderManager::decide_with_tools(self, request, tools)
    }

    fn decide_with_tools_stream<F>(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        on_delta: F,
    ) -> Result<ProviderDecision, String>
    where
        F: FnMut(ProviderStreamChunk),
    {
        ProviderManager::decide_with_tools_stream(self, request, tools, on_delta)
    }

    fn continue_with_tool_result(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        accumulated_messages: &mut Vec<Value>,
        assistant_message: Option<&Value>,
        tool_call: &ToolCall,
        tool_result: &ToolResult,
    ) -> Result<ProviderResponse, String> {
        ProviderManager::continue_with_tool_result(
            self,
            request,
            tools,
            accumulated_messages,
            assistant_message,
            tool_call,
            tool_result,
        )
    }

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
        F: FnMut(ProviderStreamChunk),
    {
        ProviderManager::continue_with_tool_result_stream(
            self,
            request,
            tools,
            accumulated_messages,
            assistant_message,
            tool_call,
            tool_result,
            on_delta,
        )
    }

    /// wave-54 C4：桥梁转发真实能力（`None` ⇒ 上游不输出 context_window/ratio）。
    fn context_window_tokens(&self) -> Option<u32> {
        ProviderManager::context_window_tokens(self)
    }

    /*
     */
    #[cfg(any())]
    fn openai_stream_message_collects_content_and_reasoning() {
        let raw_text = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"先看文件结构。\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"第 3 行是 \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"use crate::...\"}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut deltas = Vec::new();

        let message = collect_openai_sse_message(raw_text, &mut |delta| deltas.push(delta))
            .expect("stream message should parse");

        assert_eq!(message.output_text, "第 3 行是 use crate::...");
        assert_eq!(message.reasoning_content.as_deref(), Some("先看文件结构。"));
        assert_eq!(
            deltas,
            vec!["第 3 行是 ".to_string(), "use crate::...".to_string()]
        );
    }
    // */
}

#[test]
fn openai_usage_extracts_cache_hit_and_reasoning_tokens() {
    let payload = json!({
        "usage": {
            "prompt_tokens": 120,
            "prompt_cache_hit_tokens": 48,
            "completion_tokens": 32,
            "total_tokens": 152,
            "completion_tokens_details": {
                "reasoning_tokens": 12
            }
        }
    });

    let usage = extract_openai_usage(&payload).expect("usage should be extracted");
    assert_eq!(usage.input_tokens, Some(120));
    assert_eq!(usage.cache_hit_input_tokens, Some(48));
    assert_eq!(usage.reasoning_tokens, Some(12));
    assert_eq!(usage.output_tokens, Some(32));
    assert_eq!(usage.total_tokens, Some(152));
}

#[cfg(test)]
mod tests;
