use super::{
    accumulate_active_turn_call, accumulate_active_turn_cost,
    accumulate_active_turn_tool_failure, accumulate_active_turn_usage,
    accumulate_active_turn_usage_details, capture_tool_payloads_enabled, cost_details_json,
    llm_cache_prefix_attributes, llm_request_shape_attributes, llm_span_attributes_with_provider,
    llm_usage_detail_attributes,
    mark_active_turn_error, push_active_session_attribute, push_str, push_tool_payload_preview,
    sanitize_and_truncate_llm_payload, spans_allowed, start_child_span, start_child_span_at,
    to_key_values, tool_span_attributes_with_call_id, tool_span_bounds, AttrValue, KeyValue,
    LlmSpanInput, RefCell, Span, SystemTime, ToolSpanInput, ATTR_AGENT_TOOL_DURATION_MS,
    ATTR_AGENT_TOOL_ERROR, ATTR_AGENT_TOOL_STATUS, ATTR_AGENT_USAGE_ORIGIN, ATTR_GEN_AI_COMPLETION,
    ATTR_GEN_AI_COST_USD, ATTR_GEN_AI_OPERATION_NAME, ATTR_GEN_AI_PROMPT, ATTR_GEN_AI_REQUEST_MODEL,
    ATTR_GEN_AI_SPEED_TOKENS_PER_SECOND, ATTR_GEN_AI_TOOL_CALL_ID, ATTR_GEN_AI_TOOL_NAME,
    ATTR_GEN_AI_USAGE_CONTEXT_RATIO, ATTR_GEN_AI_USAGE_CONTEXT_WINDOW,
    ATTR_GEN_AI_USAGE_INPUT_TOKENS, ATTR_GEN_AI_USAGE_OUTPUT_TOKENS, ATTR_GOVERNANCE_DECISION,
    ATTR_GOVERNANCE_POLICY_VERSION, ATTR_GOVERNANCE_REASON, ATTR_GOVERNANCE_UNPRICED_TURNS,
    ATTR_GOVERNANCE_WINDOW, ATTR_LANGFUSE_OBSERVATION_COMPLETION_START_TIME,
    ATTR_LANGFUSE_OBSERVATION_COST_DETAILS, ATTR_LANGFUSE_OBSERVATION_INPUT, ATTR_LANGFUSE_OBSERVATION_MODEL_NAME,
    ATTR_LANGFUSE_OBSERVATION_OUTPUT, ATTR_LANGFUSE_OBSERVATION_TYPE,
    ATTR_LANGFUSE_OBSERVATION_USAGE_DETAILS, ATTR_LANGFUSE_SESSION_ID, ATTR_LLM_CALL_DURATION_MS,
    ATTR_LLM_CALL_GENERATION_MS, ATTR_LLM_CALL_TTFT_MS, ATTR_LLM_CONTEXT_CACHE_HIT_RATIO,
    ATTR_LLM_RETRY_WAIT_MS, ATTR_PONY_COST_PRICED, OBSERVATION_TYPE_TOOL,
    SPAN_GOVERNANCE_DECIDE, SPAN_LLM_CHAT, SPAN_TOOL_CALL, TURN_ERROR_PREFIX_LLM_FAILED,
    TURN_ERROR_PREFIX_QUOTA_BLOCKED, TURN_ERROR_PREFIX_TOOL_FAILED,
};

/// 开一个 `llm.chat` 子 span（父 = 当前活动 turn），返回守卫（`Drop` 即结束）。
///
/// 语义：属性按 `llm_span_attributes` 生成；token 用量在响应侧拿到后调用
/// [`LlmSpanGuard::record_usage`] 补写（缺失则不输出该键）。
/// 失败语义：门禁关闭/未 init 时返回空操作守卫，不 panic。
///
/// wave-53 C3：等价于 [`start_llm_span_with_provider`] 传 `provider_name = None`
/// （无展示名通道 ⇒ 不输出 `ATTR_GEN_AI_PROVIDER_NAME`）。
pub fn start_llm_span(provider_kind: &str, model: Option<&str>, operation: &str) -> LlmSpanGuard {
    start_llm_span_with_provider(provider_kind, None, model, operation)
}

/// 带供应商展示名的 `llm.chat` 子 span（wave-53 C3 附加式 API）。
///
/// 冻结契约：`gen_ai.system = gen_ai_system_enum(system)`（入参也过映射，保证幂等）；
/// `provider_name` 非空 ⇒ 输出 `ATTR_GEN_AI_PROVIDER_NAME`（展示名，如 `PonyLlm`）。
/// 与 [`start_llm_span`] 的唯一差异是多了展示名通道，其余语义（父 span/门禁/失败语义）一致。
pub fn start_llm_span_with_provider(
    system: &str,
    provider_name: Option<&str>,
    model: Option<&str>,
    operation: &str,
) -> LlmSpanGuard {
    let empty = LlmSpanGuard {
        span: None,
        input_tokens: None,
        output_tokens: None,
        reasoning_tokens: None,
        cached_input_tokens: None,
        speed: None,
        context_window: None,
        context_ratio: None,
        context_normalized_input: None,
        call_duration_ms: None,
        call_ttft_ms: None,
        retry_wait_ms: None,
        usage_origin: None,
        cost_usd: None,
        cost_details: None,
        usage_recorded: false,
        cost_recorded: false,
        request_shape_attributes: Vec::new(),
        cache_prefix_attributes: Vec::new(),
        prompt_preview: None,
        completion_preview: None,
        completion_start_time: None,
        error_message: None,
        usage_details: None,
        anthropic_cache_read_tokens: None,
        is_auxiliary_purpose: false,
    };
    if !spans_allowed() {
        return empty;
    }
    let mut attributes = to_key_values(llm_span_attributes_with_provider(
        &LlmSpanInput {
            provider_kind: system.to_string(),
            model: model.map(ToString::to_string),
            input_tokens: None,
            output_tokens: None,
            operation: operation.to_string(),
            prompt_preview: None,
            completion_preview: None,
        },
        provider_name,
    ));
    // Wave-6 K4.1：子 span 下沉会话归属（无活跃 turn / session 为空 ⇒ 不输出该键）。
    push_active_session_attribute(&mut attributes);
    let Some(span) = start_child_span(SPAN_LLM_CHAT, attributes) else {
        return empty;
    };
    LlmSpanGuard {
        span: Some(span),
        request_shape_attributes: Vec::new(),
        cache_prefix_attributes: Vec::new(),
        input_tokens: None,
        output_tokens: None,
        reasoning_tokens: None,
        cached_input_tokens: None,
        speed: None,
        context_window: None,
        context_ratio: None,
        context_normalized_input: None,
        call_duration_ms: None,
        call_ttft_ms: None,
        retry_wait_ms: None,
        usage_origin: None,
        cost_usd: None,
        cost_details: None,
        usage_recorded: false,
        cost_recorded: false,
        prompt_preview: None,
        completion_preview: None,
        completion_start_time: None,
        error_message: None,
        usage_details: None,
        anthropic_cache_read_tokens: None,
        is_auxiliary_purpose: false,
    }
}

/// `llm.chat` 子 span 守卫（`Drop` 时补 token 用量并结束 span）。
#[expect(missing_debug_implementations, reason = "holds OTel SDK Span")]
pub struct LlmSpanGuard {
    span: Option<opentelemetry_sdk::trace::Span>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    /// wave-51 C3：思考 token；`None` ⇒ 不输出 [`ATTR_GEN_AI_USAGE_REASONING_TOKENS`]。
    reasoning_tokens: Option<u64>,
    /// wave-51 C3：缓存命中输入 token；`None` ⇒ 不输出 [`ATTR_GEN_AI_USAGE_CACHED_INPUT_TOKENS`]。
    cached_input_tokens: Option<u64>,
    speed: Option<f64>,
    context_window: Option<u64>,
    context_ratio: Option<f64>,
    /// wave-54 C4：协议归一后的上下文输入（anthropic = input + cache_read + cache_creation）；
    /// 有值时 `gen_ai.usage.context_ratio` 以它作分子，否则回退 `input_tokens`。
    context_normalized_input: Option<u64>,
    /// wave-54 C1：本次调用耗时；`None` ⇒ 不输出 [`ATTR_LLM_CALL_DURATION_MS`]。
    call_duration_ms: Option<u64>,
    /// wave-54 C1：本次调用首包耗时；`None` ⇒ 不输出 [`ATTR_LLM_CALL_TTFT_MS`]（buffered 无首包）。
    call_ttft_ms: Option<u64>,
    /// B135：被排除出 duration 的重试等待；`None` ⇒ 不输出 [`ATTR_LLM_RETRY_WAIT_MS`]。
    retry_wait_ms: Option<u64>,
    /// wave-54 C3：usage 来源（`provider` | `estimated_chars`）；`None` ⇒ 不输出
    /// [`ATTR_AGENT_USAGE_ORIGIN`]（未知不得冒充真值）。
    usage_origin: Option<&'static str>,
    /// Wave-5 K4：单次调用成本（USD）；`None` ⇒ 不输出 `gen_ai.cost.usd`。
    cost_usd: Option<f64>,
    /// wave-53 C1：成本三分量 JSON（[`ATTR_LANGFUSE_OBSERVATION_COST_DETAILS`]）；
    /// `None` ⇒ 不输出该键。
    cost_details: Option<String>,
    /// wave-53 C2：是否记录过 usage（input 或 output 至少一个 `Some`）。
    usage_recorded: bool,
    /// wave-53 C2：是否记录过有效成本。
    cost_recorded: bool,
    /// 请求形状属性（模式 / 消息条数 / 是否带 system 前缀）；空 ⇒ 不输出任何键。
    request_shape_attributes: Vec<(String, AttrValue)>,
    /// 缓存前缀诊断属性（`llm.context.*`，独立于 `request_shape_attributes`）。
    cache_prefix_attributes: Vec<(String, AttrValue)>,
    /// P0-1：LLM 请求 Prompt 预览（`Drop` 时统一脱敏截断并双轨写出）。
    prompt_preview: Option<String>,
    /// P0-1：LLM 响应 Completion 预览（`Drop` 时统一脱敏截断并双轨写出）。
    completion_preview: Option<String>,
    /// Langfuse 原生流式首包时间（UTC RFC3339 毫秒精度）。
    completion_start_time: Option<String>,
    /// 上游调用失败时的脱敏错误摘要。
    error_message: Option<String>,
    /// Langfuse 细粒度用量 JSON（主要服务 Anthropic cache_read / cache_creation 拆分）。
    usage_details: Option<String>,
    /// Anthropic 缓存命中读取 token（不写入 `gen_ai.usage.cache_read.input_tokens`，仅用于 `cache_hit_ratio`）。
    anthropic_cache_read_tokens: Option<u64>,
    /// 是否为辅助调用（如 `compaction`）：用于输出 Langfuse `purpose` 元数据并避免污染父 turn 速度/耗时聚合。
    is_auxiliary_purpose: bool,
}

impl LlmSpanGuard {
    /// 覆盖本次 span 实际服务模型名（failover 换手重写模型时保持 OTel/Langfuse 归因一致）。
    pub fn record_served_model(&mut self, model: &str) {
        let trimmed = model.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(span) = self.span.as_mut() {
            span.set_attribute(KeyValue::new(ATTR_GEN_AI_REQUEST_MODEL, trimmed.to_string()));
            span.set_attribute(KeyValue::new(
                ATTR_LANGFUSE_OBSERVATION_MODEL_NAME,
                trimmed.to_string(),
            ));
        }
    }

    /// 记录响应侧 token 用量（`None` 表示缺失 → 不输出该键）。
    ///
    /// wave-53 C2：任一分量非 `None` 即视为「记录过 usage」，供 `pony.cost.priced` 三态判定。
    pub fn record_usage(&mut self, input_tokens: Option<u64>, output_tokens: Option<u64>) {
        self.input_tokens = input_tokens;
        self.output_tokens = output_tokens;
        if input_tokens.is_some() || output_tokens.is_some() {
            self.usage_recorded = true;
        }
        if self.span.is_some() {
            accumulate_active_turn_usage(input_tokens, output_tokens);
        }
    }

    /// 记录思考 token 与缓存命中输入 token（wave-51 C3）。
    ///
    /// 语义：**有值才写** —— `None` ⇒ **不得输出**对应键
    /// （`ATTR_GEN_AI_USAGE_REASONING_TOKENS` / `ATTR_GEN_AI_USAGE_CACHED_INPUT_TOKENS`）；
    /// `Some(0)` 是**有效取值**，必须原样输出 0（不得当作缺失丢弃）。
    /// 类型契约：属性值为 `i64`，`u64 -> i64` 必须**安全饱和**
    /// （超出 `i64::MAX` 钳到 `i64::MAX`），禁止 `as` 直转产生负数。
    /// 复用契约：属性映射必须复用纯函数 [`llm_usage_detail_attributes`]（与根 `agent.turn`
    /// 聚合同一份口径）；调用方负责**协议门控**缓存键（见契约 PA51-C3-T6）。
    /// 门禁关闭时守卫为空操作（零导出）。
    pub fn record_usage_details(
        &mut self,
        reasoning_tokens: Option<u64>,
        cached_input_tokens: Option<u64>,
    ) {
        self.reasoning_tokens = reasoning_tokens;
        self.cached_input_tokens = cached_input_tokens;
        if self.span.is_some() {
            accumulate_active_turn_usage_details(reasoning_tokens, cached_input_tokens);
        }
    }

    /// 记录单次调用成本（USD）。
    ///
    /// 调用方：provider 调用返回真实 usage 之后（Wave-5 K4）。
    /// 语义：`None` / 非有限 / 负值 ⇒ 不输出 `gen_ai.cost.usd`；门禁关闭时守卫为空操作
    /// （零导出），且调用方应先用 `is_span_capture_enabled` 短路掉价格计算。
    /// 同时把该成本累加到当前 turn，供 `agent.turn.cost.usd` 聚合。
    /// wave-53 C2：有效成本 ⇒ 该调用标记为「已计价」（`pony.cost.priced=true`）。
    pub fn record_cost(&mut self, cost: Option<f64>) {
        let validated = cost.filter(|value| value.is_finite() && *value >= 0.0);
        self.cost_usd = validated;
        if validated.is_some() {
            self.cost_recorded = true;
        }
        if self.span.is_some() {
            if let Some(cost) = validated {
                accumulate_active_turn_cost(cost);
            }
        }
    }

    /// 记录单次调用的成本三分量（wave-53 C1）。
    ///
    /// 冻结契约：仅当 `total_cost_usd` 为 `Some(v)` 且 `v.is_finite() && v >= 0.0` 才输出
    /// [`ATTR_LANGFUSE_OBSERVATION_COST_DETAILS`]（单行 JSON，键 `input`/`output`/`total`，
    /// 各自 `Some` 才出现，数字保留 6 位小数）；并**等价地**计入该 turn 的成本聚合
    /// （与 [`LlmSpanGuard::record_cost`] 同一聚合口径，根 span 不得漏算或重复计）。
    /// 既有 [`ATTR_GEN_AI_COST_USD`] 照旧输出（Tempo 面），故此处委托 `record_cost` 一次，
    /// **只聚合一次**。
    pub fn record_cost_components(
        &mut self,
        input_cost_usd: Option<f64>,
        output_cost_usd: Option<f64>,
        total_cost_usd: Option<f64>,
    ) {
        let Some(total) = total_cost_usd.filter(|value| value.is_finite() && *value >= 0.0) else {
            return;
        };
        self.cost_details = Some(cost_details_json(input_cost_usd, output_cost_usd, total));
        // 单一出口：`gen_ai.cost.usd`（Tempo 面）+ turn 聚合 + `pony.cost.priced` 判定。
        self.record_cost(Some(total));
    }

    /// 记录单次调用生成速度与上下文用量诊断属性。
    pub fn record_speed_and_context(
        &mut self,
        speed: Option<f64>,
        context_window: Option<u64>,
    ) {
        self.speed = speed.filter(|s| s.is_finite() && *s > 0.0);
        self.context_window = context_window.filter(|w| *w > 0);
        if let (Some(input), Some(window)) = (self.input_tokens, self.context_window) {
            if window > 0 {
                #[expect(clippy::as_conversions, clippy::cast_precision_loss, reason = "context window ratio metric")]
                let ratio = (input as f64) / (window as f64);
                self.context_ratio = Some(ratio);
            }
        }
    }

    /// wave-54 C4（ADVISORY 采纳）：记录**协议归一**的上下文输入（anthropic 含 cache_read /
    /// cache_creation，其余协议 = input）。
    ///
    /// 语义：只影响 `gen_ai.usage.context_ratio` 的**分子**——有值时优先用它，
    /// 无值回退 `gen_ai.usage.input_tokens`；`gen_ai.usage.input_tokens` 本身不上报该值
    /// （避免与 `gen_ai.usage.cache_read.input_tokens` 双计）。
    pub fn record_context_normalized_input(&mut self, context_input_tokens: Option<u64>) {
        self.context_normalized_input = context_input_tokens;
    }

    /// 记录本次调用的耗时与首包（wave-54 C1 契约）：映射 [`ATTR_LLM_CALL_DURATION_MS`] /
    /// [`ATTR_LLM_CALL_TTFT_MS`] / [`ATTR_LLM_CALL_GENERATION_MS`]。
    ///
    /// 计算口径（C1/C2 同一公式）：`generation = duration - ttft` **当且仅当** ttft 存在且
    /// `duration > ttft`；否则 `generation = duration`（`ttft > duration` 时按 C2 退化，
    /// **不**抵扣、**不**产出负值）。只做赋值，落 span 在 `Drop`。
    pub fn record_call_timing(&mut self, duration_ms: Option<u64>, ttft_ms: Option<u64>) {
        // B135：外层耗时含重试等待（失败 attempt + 退避 sleep）。这里重基到「最后一次成功
        // attempt」的纯窗口，并把被排除的等待单列成 `llm.retry.wait_ms`——两个数相加即总耗时，
        // 所以既能回答「模型多慢」，也不丢「用户等了多久」。
        // 账本是**窥视**而非取走：per-call 记录构建（`take_pure_call_window`）还要用同一份窗口。
        let rebased = pony_protocol::attempt_window::rebase_timing_to_pure_call(duration_ms, ttft_ms);
        self.call_duration_ms = rebased.duration_ms;
        self.call_ttft_ms = rebased.first_token_ms;
        self.retry_wait_ms = rebased.retry_wait_ms;
        // Issue #5：仅暂存重基后的耗时与首包；向当前活动 turn 的真值累加移至 `Drop`，
        // 确保无论调用方先调 `record_call_timing` 还是先调 `record_usage`，`output_tokens` 均已就位。
    }

    /// 记录 usage 来源（wave-54 C1/C3 契约）：映射 [`ATTR_AGENT_USAGE_ORIGIN`]
    /// （`provider` | `estimated_chars`）。`None` ⇒ 键缺席（禁止默认值占位）。
    pub fn record_usage_origin(&mut self, origin: Option<&'static str>) {
        self.usage_origin = origin;
    }

    /// 记录本次请求的组装形状（模式 / 消息条数 / 是否带 system 前缀 / 传输方式）。
    ///
    /// 语义：四键同生同灭，映射见 [`llm_request_shape_attributes`]；门禁关闭时为空操作。
    /// `messages` 必须是**实际发出的**消息条数（native transcript 优先），`has_system_prefix`
    /// 必须是对同一消息序列首条 role 的真实判定，`transport` 必须是实际传输方式
    /// （`LLM_REQUEST_TRANSPORT_STREAM` / `LLM_REQUEST_TRANSPORT_BUFFERED`）——
    /// 三者都不得用占位值。
    #[expect(clippy::fn_params_excessive_bools, reason = "request shape flags")]
    pub fn record_request_shape(
        &mut self,
        mode: &'static str,
        messages: usize,
        has_system_prefix: bool,
        transport: &'static str,
    ) {
        let mut attrs =
            llm_request_shape_attributes(mode, messages, has_system_prefix, transport);
        // 生产主对话循环模式为 `initial` / `tool_followup` / `tool_recovery`；
        // 仅非主循环辅助调用（如 `compaction`）附加 Langfuse `purpose` 并跳过父 turn 速率累加。
        let is_auxiliary = !mode.is_empty()
            && !matches!(mode, "initial" | "tool_followup" | "tool_recovery" | "turn");
        self.is_auxiliary_purpose = is_auxiliary;
        if is_auxiliary {
            attrs.push((
                super::ATTR_LANGFUSE_OBSERVATION_METADATA_PURPOSE.to_string(),
                AttrValue::Str(mode.to_string()),
            ));
        }
        self.request_shape_attributes = attrs;
    }

    /// 记录本次 LLM 请求的缓存前缀诊断属性（非 PII，独立于 `record_request_shape`）。
    ///
    /// 门禁关闭时为空操作（零分配、零导出）。
    #[expect(clippy::fn_params_excessive_bools, reason = "explicit prompt_cache_key_present flag")]
    pub fn record_cache_prefix_diagnostics(
        &mut self,
        stable_prefix_hash: Option<&str>,
        prefix_mutation_reasons: Option<&str>,
        prompt_cache_key_present: bool,
    ) {
        if self.span.is_none() {
            return;
        }
        self.cache_prefix_attributes = llm_cache_prefix_attributes(
            stable_prefix_hash,
            prefix_mutation_reasons,
            prompt_cache_key_present,
        );
    }

    /// 记录本次 LLM 请求 Prompt 预览（门禁关闭或 `PONY_AGENT_CAPTURE_LLM_PAYLOADS=0` 时零存储）。
    pub fn record_prompt_preview(&mut self, prompt: &str) {
        if self.span.is_some()
            && super::capture_llm_payloads_enabled()
            && !prompt.trim().is_empty()
        {
            self.prompt_preview = Some(prompt.to_string());
        }
    }

    /// 记录本次 LLM 响应 Completion 预览（门禁关闭或 `PONY_AGENT_CAPTURE_LLM_PAYLOADS=0` 时零存储）。
    pub fn record_completion_preview(&mut self, completion: &str) {
        if self.span.is_some()
            && super::capture_llm_payloads_enabled()
            && !completion.trim().is_empty()
        {
            self.completion_preview = Some(completion.to_string());
        }
    }

    /// 记录流式首包到来的墙钟时间戳（写入 Langfuse 原生 `completion_start_time`）。
    pub fn record_completion_start_time(&mut self, at: SystemTime) {
        if self.span.is_some() {
            let formatted = chrono::DateTime::<chrono::Utc>::from(at)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            self.completion_start_time = Some(formatted);
        }
    }

    /// 当无活跃 `agent.turn`（如独立手动 `/compact`）时补写 `langfuse.session.id`，
    /// 避免独立 LLM 调用在 Langfuse 成为无会话归属的孤儿 span。
    pub fn record_session_id_fallback(&mut self, session_id: &str) {
        let trimmed = session_id.trim();
        if trimmed.is_empty() || crate::otel::current_active_turn_session_id().is_some() {
            return;
        }
        if let Some(span) = self.span.as_mut() {
            span.set_attribute(KeyValue::new(
                ATTR_LANGFUSE_SESSION_ID,
                crate::ponysentry::sanitize(trimmed),
            ));
        }
    }

    /// 记录上游调用失败（仅置本 `llm.chat` span 为 `Status::error`，不向父 `agent.turn` 传播）。
    /// 供尽力而为的辅助调用（如 `auto_compact_before_turn`）使用，避免辅助失败污染正常完成的主 turn。
    pub fn record_error_without_turn_propagation(&mut self, error: &str) {
        if self.span.is_none() {
            return;
        }
        let sanitized = crate::ponysentry::sanitize(error);
        let trimmed = sanitized.trim();
        let message = if trimmed.is_empty() {
            "llm call failed".to_string()
        } else if trimmed.chars().count() > 512 {
            let mut out: String = trimmed.chars().take(512).collect();
            out.push_str("…[truncated]");
            out
        } else {
            trimmed.to_string()
        };
        self.error_message = Some(message);
    }

    /// 记录上游调用失败（脱敏后置 `Status::error` 并向活动 turn 聚合错误）。
    pub fn record_error(&mut self, error: &str) {
        if self.span.is_none() {
            return;
        }
        self.record_error_without_turn_propagation(error);
        mark_active_turn_error(TURN_ERROR_PREFIX_LLM_FAILED);
    }

    /// 记录 Anthropic 协议的细粒度缓存用量：写入 `langfuse.observation.usage_details` JSON，
    /// 并保留 `cache_read` 以计算归一化的 `llm.context.cache_hit_ratio`（不破坏 PA51-C3-T6 冻结契约）。
    pub fn record_anthropic_cache_usage(
        &mut self,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cache_read_tokens: Option<u64>,
        cache_creation_tokens: Option<u64>,
    ) {
        if self.span.is_none() || (cache_read_tokens.is_none() && cache_creation_tokens.is_none()) {
            return;
        }
        let mut map = serde_json::Map::new();
        let mut any_component = false;
        let mut total = 0u64;
        for (key, value) in [
            ("input", input_tokens),
            ("output", output_tokens),
            ("cache_read_input_tokens", cache_read_tokens),
            ("cache_creation_input_tokens", cache_creation_tokens),
        ] {
            if let Some(count) = value {
                map.insert(key.to_string(), serde_json::Value::from(count));
                total = total.saturating_add(count);
                any_component = true;
            }
        }
        if any_component {
            map.insert("total".to_string(), serde_json::Value::from(total));
            if let Ok(json) = serde_json::to_string(&map) {
                self.usage_details = Some(json);
            }
        }
        if cache_read_tokens.is_some() {
            self.anthropic_cache_read_tokens = cache_read_tokens;
        }
        if self.context_normalized_input.is_none() {
            let normalized = input_tokens
                .unwrap_or(0)
                .saturating_add(cache_read_tokens.unwrap_or(0))
                .saturating_add(cache_creation_tokens.unwrap_or(0));
            if normalized > 0 {
                self.context_normalized_input = Some(normalized);
            }
        }
    }
}

#[expect(clippy::as_conversions, clippy::cast_precision_loss, reason = "telemetry speed/ratio metrics")]
impl Drop for LlmSpanGuard {
    fn drop(&mut self) {
        if let Some(span) = self.span.as_mut() {
            if let Some(input_tokens) = self.input_tokens {
                span.set_attribute(KeyValue::new(
                    ATTR_GEN_AI_USAGE_INPUT_TOKENS,
                    i64::try_from(input_tokens).unwrap_or(i64::MAX),
                ));
            }
            if let Some(output_tokens) = self.output_tokens {
                span.set_attribute(KeyValue::new(
                    ATTR_GEN_AI_USAGE_OUTPUT_TOKENS,
                    i64::try_from(output_tokens).unwrap_or(i64::MAX),
                ));
            }
            if let Some(speed) = self.speed {
                span.set_attribute(KeyValue::new(
                    ATTR_GEN_AI_SPEED_TOKENS_PER_SECOND,
                    speed,
                ));
            }
            if let Some(context_window) = self.context_window {
                span.set_attribute(KeyValue::new(
                    ATTR_GEN_AI_USAGE_CONTEXT_WINDOW,
                    i64::try_from(context_window).unwrap_or(i64::MAX),
                ));
            }
            // wave-54 C4：ratio 分子优先用协议归一输入（有值时），否则回退 raw input。
            let context_ratio = match (self.context_normalized_input.or(self.input_tokens), self.context_window) {
                (Some(input), Some(window)) if window > 0 => {
                    Some((input as f64) / (window as f64))
                }
                _ => self.context_ratio,
            };
            if let Some(context_ratio) = context_ratio {
                span.set_attribute(KeyValue::new(
                    ATTR_GEN_AI_USAGE_CONTEXT_RATIO,
                    context_ratio,
                ));
            }
            // ADR 0055 P1-5：前缀缓存命中率（OpenAI 用 cached/input；Anthropic 用 cache_read/归一上下文输入）。
            if let Some((cached, denom)) = self
                .cached_input_tokens
                .and_then(|cached| {
                    self.context_normalized_input
                        .or(self.input_tokens)
                        .filter(|denom| *denom > 0)
                        .map(|denom| (cached, denom))
                })
                .or_else(|| {
                    self.anthropic_cache_read_tokens.and_then(|cached| {
                        self.context_normalized_input
                            .filter(|denom| *denom > 0)
                            .map(|denom| (cached, denom))
                    })
                })
            {
                let ratio = ((cached as f64) / (denom as f64)).clamp(0.0, 1.0);
                span.set_attribute(KeyValue::new(ATTR_LLM_CONTEXT_CACHE_HIT_RATIO, ratio));
            }
            if let Some(usage_details) = self.usage_details.take() {
                span.set_attribute(KeyValue::new(
                    ATTR_LANGFUSE_OBSERVATION_USAGE_DETAILS,
                    usage_details,
                ));
            }
            // wave-54 C1：本次调用耗时 / 首包 / 生成耗时——键不存在即「未知」
            // （buffered 无首包 ⇒ 无 ttft 键；`duration <= ttft` ⇒ generation 退化为 duration）。
            if let Some(duration_ms) = self.call_duration_ms {
                span.set_attribute(KeyValue::new(
                    ATTR_LLM_CALL_DURATION_MS,
                    i64::try_from(duration_ms).unwrap_or(i64::MAX),
                ));
                let generation_ms = match self.call_ttft_ms {
                    Some(ttft_ms) if duration_ms > ttft_ms => duration_ms - ttft_ms,
                    _ => duration_ms,
                };
                span.set_attribute(KeyValue::new(
                    ATTR_LLM_CALL_GENERATION_MS,
                    i64::try_from(generation_ms).unwrap_or(i64::MAX),
                ));
            }
            // B135：被排除的重试等待。无重试 ⇒ 无键（禁止 0 占位冒充真值）。
            if let Some(wait_ms) = self.retry_wait_ms.filter(|ms| *ms > 0) {
                // `as` 会新增 `clippy::as_conversions` / `cast_possible_wrap` 计数（棘轮门按键冻结），
                // 故用饱和转换：毫秒量级不可能溢出，这里只是不引入新的 cast 告警。
                let wait_ms = i64::try_from(wait_ms).unwrap_or(i64::MAX);
                span.set_attribute(KeyValue::new(ATTR_LLM_RETRY_WAIT_MS, wait_ms));
            }
            if let Some(ttft_ms) = self.call_ttft_ms {
                span.set_attribute(KeyValue::new(ATTR_LLM_CALL_TTFT_MS, i64::try_from(ttft_ms).unwrap_or(i64::MAX)));
            }
            // wave-54 C3：usage 来源（未知 ⇒ 键缺席，估算值必须可辨识）。
            if let Some(origin) = self.usage_origin {
                span.set_attribute(KeyValue::new(ATTR_AGENT_USAGE_ORIGIN, origin));
            }
            if let Some(cost) = self.cost_usd {
                span.set_attribute(KeyValue::new(ATTR_GEN_AI_COST_USD, cost));
            }
            // wave-53 C1：成本三分量（Langfuse 语义轨）——单行 JSON 字符串，仅 total 有效时存在。
            if let Some(details) = self.cost_details.as_deref() {
                span.set_attribute(KeyValue::new(
                    ATTR_LANGFUSE_OBSERVATION_COST_DETAILS,
                    details.to_string(),
                ));
            }
            // wave-53 C2：未计价显式标记三态——有 usage 无成本 ⇒ false；有成本 ⇒ true；
            // 两者皆无 ⇒ **不输出**该键（「未知」不等于「未计价」，禁止 false 占位）。
            let priced = if self.cost_recorded {
                Some(true)
            } else if self.usage_recorded {
                Some(false)
            } else {
                None
            };
            if let Some(priced) = priced {
                span.set_attribute(KeyValue::new(ATTR_PONY_COST_PRICED, priced));
            }
            // wave-51 C3：细分用量（思考/缓存命中）——与根 `agent.turn` 聚合同一份映射，
            // `None` 不产出键、`Some(0)` 原样输出 0。
            for attribute in
                to_key_values(llm_usage_detail_attributes(self.reasoning_tokens, self.cached_input_tokens))
            {
                span.set_attribute(attribute);
            }
            // 请求形状（模式/条数/system 前缀）——上下文重建类缺陷的检索键。
            if !self.request_shape_attributes.is_empty() {
                let request_attributes = std::mem::take(&mut self.request_shape_attributes);
                for attribute in to_key_values(request_attributes) {
                    span.set_attribute(attribute);
                }
            }
            // 缓存前缀诊断（稳定前缀指纹/客户端变更原因/prompt_cache_key 存在性）。
            if !self.cache_prefix_attributes.is_empty() {
                let cache_attributes = std::mem::take(&mut self.cache_prefix_attributes);
                for attribute in to_key_values(cache_attributes) {
                    span.set_attribute(attribute);
                }
            }
            if super::capture_llm_payloads_enabled() {
                if let Some(prompt) = self
                    .prompt_preview
                    .as_deref()
                    .and_then(sanitize_and_truncate_llm_payload)
                {
                    span.set_attribute(KeyValue::new(ATTR_GEN_AI_PROMPT, prompt.clone()));
                    span.set_attribute(KeyValue::new(ATTR_LANGFUSE_OBSERVATION_INPUT, prompt));
                }
                if let Some(completion) = self
                    .completion_preview
                    .as_deref()
                    .and_then(sanitize_and_truncate_llm_payload)
                {
                    span.set_attribute(KeyValue::new(ATTR_GEN_AI_COMPLETION, completion.clone()));
                    span.set_attribute(KeyValue::new(ATTR_LANGFUSE_OBSERVATION_OUTPUT, completion));
                }
            }
            if let Some(completion_start_time) = self.completion_start_time.take() {
                span.set_attribute(KeyValue::new(
                    ATTR_LANGFUSE_OBSERVATION_COMPLETION_START_TIME,
                    completion_start_time,
                ));
            }
            if let Some(error_message) = self.error_message.take() {
                span.set_status(opentelemetry::trace::Status::error(error_message));
            }
            // Issue #5：在 Drop 时统一向当前活动 turn 累加主循环有效调用真值，彻底消除
            // `record_call_timing` 早于 `record_usage` 调用时 `output_tokens=None` 被静默丢弃的时序缺陷；
            // 辅助调用（如 `compaction`）不计入父 turn 速度/耗时聚合，与 `provider_call_records` 口径一致。
            if !self.is_auxiliary_purpose
                && (self.call_duration_ms.is_some() || self.call_ttft_ms.is_some())
            {
                accumulate_active_turn_call(
                    self.call_duration_ms,
                    self.call_ttft_ms,
                    self.output_tokens,
                );
            }
            span.end();
        }
    }
}

/// 打开治理决策 span（`governance.decide`），返回守卫（Drop 即结束）。
///
/// 契约 G5.1：**只**在宏观决策调度入口使用；纯函数内部严禁加 span。
/// 门禁关闭/无 provider 时返回空操作守卫（零分配零导出）。
pub fn start_governance_decide_span() -> GovernanceDecideGuard {
    if !spans_allowed() {
        return GovernanceDecideGuard { span: None };
    }
    let mut attributes = vec![KeyValue::new(
        ATTR_GEN_AI_OPERATION_NAME,
        "governance.decide",
    )];
    // wave-51 C2（审计 §4 P0-2）：治理决策子 span 下沉会话归属，使 Langfuse 会话过滤 9/9 命中。
    // 无活跃 turn / session 为空 ⇒ 该函数不压入任何键（禁止空串占位）。
    push_active_session_attribute(&mut attributes);
    let span = start_child_span(SPAN_GOVERNANCE_DECIDE, attributes);
    GovernanceDecideGuard { span }
}

/// 治理决策 span 守卫；只允许写入 G5 白名单属性。
#[expect(missing_debug_implementations, reason = "holds OTel SDK Span")]
pub struct GovernanceDecideGuard {
    span: Option<opentelemetry_sdk::trace::Span>,
}

impl GovernanceDecideGuard {
    /// 记录决策判定结果（白名单属性；缺失值不输出键）。
    ///
    /// 参数：窗口标签、决策标签、原因标签、策略版本、未计价 turn 数。
    pub fn record_verdict(
        &mut self,
        window: &str,
        decision: &str,
        reason: Option<&str>,
        policy_version: &str,
        unpriced_turns: u64,
    ) {
        let Some(span) = self.span.as_mut() else {
            return;
        };
        if !window.trim().is_empty() {
            span.set_attribute(KeyValue::new(ATTR_GOVERNANCE_WINDOW, window.to_string()));
        }
        if !decision.trim().is_empty() {
            span.set_attribute(KeyValue::new(ATTR_GOVERNANCE_DECISION, decision.to_string()));
        }
        if let Some(reason) = reason.filter(|value| !value.trim().is_empty()) {
            span.set_attribute(KeyValue::new(ATTR_GOVERNANCE_REASON, reason.to_string()));
        }
        if !policy_version.trim().is_empty() {
            span.set_attribute(KeyValue::new(
                ATTR_GOVERNANCE_POLICY_VERSION,
                policy_version.to_string(),
            ));
        }
        span.set_attribute(KeyValue::new(
            ATTR_GOVERNANCE_UNPRICED_TURNS,
            i64::try_from(unpriced_turns).unwrap_or(i64::MAX),
        ));
        if decision == "block" {
            span.set_status(opentelemetry::trace::Status::error("quota_blocked".to_string()));
            // PA-154/F6：治理 block 除子 span 置错外，同时向活动 turn 聚合（根 span 承接）。
            mark_active_turn_error(TURN_ERROR_PREFIX_QUOTA_BLOCKED);
        }
    }
}

impl Drop for GovernanceDecideGuard {
    fn drop(&mut self) {
        if let Some(mut span) = self.span.take() {
            span.end();
        }
    }
}

thread_local! {
    /// 当前线程正在执行的工具父链（`call_id → traceparent`）。
    ///
    /// 工具**执行期间**子代理/队友读取栈顶，把自己的 turn span 挂到 `tool.call` 下；
    /// guard Drop 时按 call_id 摘除，嵌套工具调用（workspace_batch）天然后进先出。
    pub(super) static TOOL_SPAN_PARENTS: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
    /// 已开始、尚未记账的 `tool.call` span。等 `record_tool_call_span_*` 补写
    /// status / result / duration 后结束，保证「一个工具调用只有一个 span」。
    ///
    /// 用 `Vec` 而非 `HashMap`：需要 FIFO 淘汰最旧项（取消/异常路径可能永不记账，
    /// 封顶后必须主动 `end` 掉最旧 span，否则线程内 span 无界堆积且永远不导出）。
    pub(super) static PENDING_TOOL_SPANS: RefCell<Vec<(String, opentelemetry_sdk::trace::Span)>> =
        const { RefCell::new(Vec::new()) };
}

/// 未记账 span 的线程内上限。仅防御异常路径（正常路径 record 必被调用、即刻取走）。
pub(super) const PENDING_TOOL_SPANS_MAX: usize = 64;

/// 把预创建的 `tool.call` span 登记为「待记账」（供 [`take_pending_tool_span`] 取回）。
pub(super) fn stash_pending_tool_span(call_id: String, span: opentelemetry_sdk::trace::Span) {
    PENDING_TOOL_SPANS.with(|pending| {
        let mut pending = pending.borrow_mut();
        if pending.len() >= PENDING_TOOL_SPANS_MAX && !pending.is_empty() {
            let (_, mut stale) = pending.remove(0);
            stale.end();
        }
        pending.push((call_id, span));
    });
}

/// 按 `call_id` 取回并移除预创建的 `tool.call` span；未预创建（或已记账）⇒ `None`。
pub(super) fn take_pending_tool_span(call_id: &str) -> Option<opentelemetry_sdk::trace::Span> {
    PENDING_TOOL_SPANS.with(|pending| {
        let mut pending = pending.borrow_mut();
        let position = pending.iter().rposition(|(id, _)| id == call_id)?;
        Some(pending.remove(position).1)
    })
}

/// 工具执行前的父链 guard：Drop 时把本工具从父链摘除（span 本身留给记账入口结束）。
#[derive(Debug)]
pub struct ToolCallSpanGuard {
    call_id: String,
}

#[cfg(test)]
impl ToolCallSpanGuard {
    pub(super) fn for_test(call_id: String) -> Self {
        Self { call_id }
    }
}

impl Drop for ToolCallSpanGuard {
    fn drop(&mut self) {
        TOOL_SPAN_PARENTS.with(|stack| {
            let mut stack = stack.borrow_mut();
            if let Some(position) = stack.iter().rposition(|(id, _)| id == &self.call_id) {
                stack.remove(position);
            }
        });
        // M5：panic 或早退未走记账入口时，立即收割并结束未完成的 tool.call span，避免线程局部堆积。
        if let Some(mut span) = take_pending_tool_span(&self.call_id) {
            span.set_attribute(KeyValue::new(ATTR_AGENT_TOOL_STATUS, "aborted"));
            span.set_status(opentelemetry::trace::Status::error(
                "tool_span_dropped_without_finish",
            ));
            span.end();
        }
    }
}

/// 在工具**执行前**创建 `tool.call` span，并登记为当前线程的工具父链栈顶。
///
/// 为什么需要它：旧实现要等工具返回、拿到 duration 后才 backdate 创建 span，导致执行期间
/// 派生的子代理 turn 只能挂到 `agent.turn` 下（与 `tool.call` 成兄弟节点）。前移后
/// `current_traceparent()` 返回工具 span，子 turn 成为真正的子节点；记账入口按 `call_id`
/// 取回同一 span 补齐终态，不产生第二个 span。
///
/// 门禁关闭 / `call_id` 缺失时返回 `None`（零分配，行为与旧路径一致）。
pub fn begin_tool_call_span(
    call_id: Option<&str>,
    tool_name: &str,
    args_preview: Option<&str>,
) -> Option<ToolCallSpanGuard> {
    if !spans_allowed() {
        return None;
    }
    let call_id = call_id.map(str::trim).filter(|value| !value.is_empty())?;
    // 起点只写「执行前已确定」的属性；status/result/duration 由记账入口补写，
    // 避免同名键重复（SDK 的 set_attribute 是 append 语义）。
    let mut attributes: Vec<(String, AttrValue)> = Vec::with_capacity(3);
    push_str(&mut attributes, ATTR_GEN_AI_TOOL_NAME, tool_name);
    push_str(
        &mut attributes,
        ATTR_LANGFUSE_OBSERVATION_TYPE,
        OBSERVATION_TYPE_TOOL,
    );
    push_str(&mut attributes, ATTR_GEN_AI_TOOL_CALL_ID, call_id);
    if capture_tool_payloads_enabled() {
        if let Some(args) = args_preview {
            push_tool_payload_preview(&mut attributes, ATTR_LANGFUSE_OBSERVATION_INPUT, args);
        }
    }
    let span = start_child_span(SPAN_TOOL_CALL, to_key_values(attributes))?;
    let span_context = span.span_context().clone();
    if !span_context.is_valid() {
        return None;
    }
    let traceparent = format!(
        "00-{}-{}-01",
        span_context.trace_id(),
        span_context.span_id()
    );
    TOOL_SPAN_PARENTS.with(|stack| {
        stack.borrow_mut().push((call_id.to_string(), traceparent));
    });
    stash_pending_tool_span(call_id.to_string(), span);
    Some(ToolCallSpanGuard {
        call_id: call_id.to_string(),
    })
}

/// 结束预创建的 `tool.call` span（补写终态属性后按真实 duration 回填结束时刻）。
pub(super) fn finish_pending_tool_span(span: &mut opentelemetry_sdk::trace::Span, input: &ToolSpanInput) {
    // Wave-6 K4.1：span 在工具执行前创建（当时不写会话归属），终态由记账入口按同一份
    // 活跃 turn 快照补写，保证与 backdate 路径的属性集一致。
    let mut session_attributes: Vec<KeyValue> = Vec::with_capacity(3);
    push_active_session_attribute(&mut session_attributes);
    for attribute in session_attributes {
        span.set_attribute(attribute);
    }
    span.set_attribute(KeyValue::new(
        ATTR_AGENT_TOOL_STATUS,
        input.status.clone(),
    ));
    if let Some(duration_ms) = input.duration_ms {
        span.set_attribute(KeyValue::new(
            ATTR_AGENT_TOOL_DURATION_MS,
            i64::try_from(duration_ms).unwrap_or(i64::MAX),
        ));
    }
    if let Some(error) = input
        .error
        .as_deref()
        .filter(|_| input.status != "suspended")
        .and_then(super::span_attrs::tool_error_value)
    {
        span.set_attribute(KeyValue::new(ATTR_AGENT_TOOL_ERROR, error));
    }
    if capture_tool_payloads_enabled() {
        if let Some(result) = input.result_preview.as_deref() {
            let mut attributes: Vec<(String, AttrValue)> = Vec::with_capacity(1);
            push_tool_payload_preview(
                &mut attributes,
                ATTR_LANGFUSE_OBSERVATION_OUTPUT,
                result,
            );
            for (key, value) in attributes {
                if let AttrValue::Str(text) = value {
                    span.set_attribute(KeyValue::new(key, text));
                }
            }
        }
    }
    if input.status != "suspended"
        && (input.status == "failed" || input.status == "error" || input.error.is_some())
    {
        let err_desc = input
            .error
            .as_deref()
            .map_or_else(|| "tool call failed".to_string(), crate::ponysentry::sanitize);
        span.set_status(opentelemetry::trace::Status::error(err_desc));
    }
    let (_, ended_at) = tool_span_bounds(SystemTime::now(), input.duration_ms);
    span.end_with_timestamp(ended_at);
}

/// 记一个 `tool.call` 子 span（一次工具执行 = 一个 span，创建即结束）。
///
/// 调用方：工具活动落库点（`TurnToolActivity` 生成处）。门禁关闭时为空操作。
/// wave-53 C6：旧入口等价于 [`record_tool_call_span_with_call_id`] 传 `call_id = None`
/// （不输出 [`ATTR_GEN_AI_TOOL_CALL_ID`]）。
///
/// L3-A review-wave53-a（NFR_VIOLATION 修复）：门禁判定**先于** `input.clone()` ——
/// 门禁关闭（生产默认）时直接返回，零克隆/零分配；语义与被委托函数完全一致。
pub fn record_tool_call_span(input: &ToolSpanInput) {
    if !spans_allowed() {
        return;
    }
    record_tool_call_span_with_call_id(input.clone(), None);
}

/// 带模型侧 tool call id 的工具 span 记录入口（wave-53 C6 附加式 API）。
///
/// 冻结契约：属性走 [`tool_span_attributes_with_call_id`]；`call_id` 非空 ⇒ 输出
/// [`ATTR_GEN_AI_TOOL_CALL_ID`]；失败聚合/backdate/会话归属等语义与 [`record_tool_call_span`]
/// 完全一致。旧函数等价于传 `None` 委托本函数。
///
/// wave-53 C4：`status != "success"` ⇒ 累加当前活动 turn 的工具失败计数（供根 span
/// `agent.turn.tool_failures` / `agent.turn.degraded`）。既有错误聚合谓词（F5）零变更。
pub fn record_tool_call_span_with_call_id(input: ToolSpanInput, call_id: Option<String>) {
    record_tool_call_span_with_call_id_and_kind(input, call_id, None);
}

/// 工具错误种类中**不得**提升为整轮 error 的白名单（ADR 0055）。
///
/// `non_zero_exit` 是命令级语义信号（`grep` 无匹配返回 1、`git diff --quiet` 有差异返回 1
/// 都属正常），把它算作整轮失败会让「错误率」失去意义：实测最近 3 条生产 trace
/// （`f47fd028` / `a1751e1`, `a66af1c4`）全部 `phase=completed` + `outcome=error`
/// （`tool_error: tool_failed`），而轮次本身已正常给出答复。
///
/// 语义边界：工具 span 仍然保持 `status=ERROR` + `agent.tool.error`（失败事实不隐藏），
/// `agent.turn.tool_failures` / `agent.turn.degraded` 计数不改（降级语义不变），
/// 仅**不**把根 span 的 outcome 与状态码改为 error。
pub fn tool_error_kind_is_turn_fatal(kind: Option<&str>) -> bool {
    match kind.map(str::trim) {
        Some(kind) if kind.eq_ignore_ascii_case("non_zero_exit") => false,
        // 未知/缺失种类 fail-closed：照旧提升为整轮错误（不许靠缺字段洗白失败率）。
        _ => true,
    }
}

/// 工具错误种类中属于**正常交互挂起**（非失败）的白名单。
///
/// `control_outcome_pending` 是 `Ask` / 审批控制请求触发的暂停信号，不是工具执行异常；
/// 将其按失败统计会污染 Langfuse 的工具与整轮错误率。
pub fn tool_error_kind_is_suspended(kind: Option<&str>) -> bool {
    matches!(
        kind.map(str::trim),
        Some(kind) if kind.eq_ignore_ascii_case("control_outcome_pending")
    )
}

/// 带工具错误种类的工具 span 记录入口（ADR 0055 附加式 API）。
///
/// 与 [`record_tool_call_span_with_call_id`] 的唯一差别：`error_kind` 参与
/// [`tool_error_kind_is_turn_fatal`] / [`tool_error_kind_is_suspended`] 判定，
/// 决定是否向活动 turn 聚合根错误。
#[expect(clippy::needless_pass_by_value, reason = "public telemetry helper signature")]
pub fn record_tool_call_span_with_call_id_and_kind(
    mut input: ToolSpanInput,
    call_id: Option<String>,
    error_kind: Option<&str>,
) {
    if !spans_allowed() {
        return;
    }
    let suspended = input.status == "suspended" || tool_error_kind_is_suspended(error_kind);
    if suspended {
        input.status = "suspended".to_string();
        input.error = None;
    }
    let mut attributes = to_key_values(tool_span_attributes_with_call_id(
        &input,
        call_id.as_deref(),
    ));
    // Wave-6 K4.1：tool.call 同样携带会话归属。
    push_active_session_attribute(&mut attributes);
    // wave-53 C4：失败计数（`status != "success"` 且非 `suspended`）——与 F5 错误聚合谓词**解耦**，
    // F5 语义（`failed` / `error` / 带 error 摘要）零变更。
    if !suspended && input.status != "success" {
        accumulate_active_turn_tool_failure();
    }
    // F5 失败谓词（`failed` / `error` / 带 error 摘要）：同一判定既写子 span 状态，
    // 也向活动 turn 聚合（PA-154：根 span 承接失败，否则按根状态告警全漏）。
    // ADR 0055：`non_zero_exit` 只算「降级」，不再污染整轮 outcome / 根状态。
    let failed = !suspended
        && (input.status == "failed" || input.status == "error" || input.error.is_some());
    if failed && tool_error_kind_is_turn_fatal(error_kind) {
        mark_active_turn_error(TURN_ERROR_PREFIX_TOOL_FAILED);
    }
    // P3：工具执行前已 `begin_tool_call_span` ⇒ 取回同一个 span 补写终态并结束，
    // 不再另建第二个（否则子代理 turn 挂在一个永不导出的 span 上）。
    // 未预创建（旧调用点 / 门禁关闭 / call_id 缺失）⇒ 逐字回落 backdate 路径。
    if let Some(call_id) = call_id.as_deref() {
        if let Some(mut span) = take_pending_tool_span(call_id) {
            finish_pending_tool_span(&mut span, &input);
            return;
        }
    }
    // T11：span 必须覆盖**真实执行区间**。此前 `start_child_span` + 立即 `end()` 只覆盖
    // 登记动作（实测：829ms 的工具被导出成 0.002ms 的 span，瀑布图上工具耗时不可见，
    // 真值只存在于属性 `agent.tool.duration_ms`）。用 duration 反推起点并 backdate。
    let (started_at, ended_at) = tool_span_bounds(SystemTime::now(), input.duration_ms);
    if let Some(mut span) = start_child_span_at(SPAN_TOOL_CALL, attributes, started_at) {
        if failed {
            let err_desc = input
                .error
                .as_deref()
                .map_or_else(|| "tool call failed".to_string(), crate::ponysentry::sanitize);
            span.set_status(opentelemetry::trace::Status::error(err_desc));
        }
        // 失败路径同样 end：`set_status` 之后直接 end，绝不提前 return → span 不泄漏。
        span.end_with_timestamp(ended_at);
    }
}

#[cfg(test)]
mod compaction_span_tests {
    use super::*;

    #[test]
    fn record_error_without_turn_propagation_does_not_poison_active_turn() {
        let _turn = crate::otel::begin_turn_trace("compaction-sess-1", "compaction-turn-1", 1);
        let mut guard = start_llm_span_with_provider("openai", Some("deepseek"), Some("deepseek-chat"), "chat");
        guard.record_error_without_turn_propagation("compaction timeout");
        drop(guard);
        let propagated = crate::otel::take_active_turn_error();
        assert!(
            propagated.is_none(),
            "compaction 辅助调用失败不得污染父 agent.turn 的 error 状态，got: {propagated:?}"
        );
    }

    #[test]
    fn record_session_id_fallback_is_safe_without_active_turn() {
        let mut guard = start_llm_span_with_provider("openai", Some("deepseek"), Some("deepseek-chat"), "chat");
        guard.record_session_id_fallback("manual-compact-session");
        drop(guard);
    }
}
