// ---------------------------------------------------------------- span 名（冻结）

/// Turn root span 名。语义：一个 turn 对应一棵 trace 的根 span，子 span 与之同 trace_id。
pub const SPAN_AGENT_TURN: &str = "agent.turn";

/// LLM 调用子 span 名。语义：一次模型请求一个 span，父 span 为 [`SPAN_AGENT_TURN`]。
pub const SPAN_LLM_CHAT: &str = "llm.chat";

/// 工具调用子 span 名。语义：一次工具执行一个 span，父 span 为 [`SPAN_AGENT_TURN`]。
pub const SPAN_TOOL_CALL: &str = "tool.call";
/// r3-dim3 F2：无头宿主超时锚点 span（挂在根 turn SpanContext 下，绝不造孤儿 trace）。
pub const SPAN_HEADLESS_TIMEOUT: &str = "headless.timeout";
/// P0 专项 3 (3-M2, OBS-DEBT-COMPACT-SPAN-1)：会话压缩显式容器 span 名。
pub const SPAN_SESSION_COMPACT: &str = "agent.session.compact";

// ------------------------------------------------------------ 属性键（OTel GenAI 惯例）

/// 模型供应商种类（如 `anthropic` / `openai`）。语义轨路由谓词之一：缺失则 Langfuse 收不到。
pub const ATTR_GEN_AI_SYSTEM: &str = "gen_ai.system";

/// 请求模型名。契约名（非 `gen_ai.model`）。
pub const ATTR_GEN_AI_REQUEST_MODEL: &str = "gen_ai.request.model";

/// 输入 token 数。
pub const ATTR_GEN_AI_USAGE_INPUT_TOKENS: &str = "gen_ai.usage.input_tokens";

/// 输出 token 数。
pub const ATTR_GEN_AI_USAGE_OUTPUT_TOKENS: &str = "gen_ai.usage.output_tokens";

/// P0-1：OTel GenAI 语义轨 Prompt 预览（脱敏 + 截断后）。
pub const ATTR_GEN_AI_PROMPT: &str = "gen_ai.prompt";

/// P0-1：OTel GenAI 语义轨 Completion 预览（脱敏 + 截断后）。
pub const ATTR_GEN_AI_COMPLETION: &str = "gen_ai.completion";

/// 思考（推理）token 数（wave-51 C3 契约键；ADR 0055 起重命名为自有维度）。
///
/// semconv 口径（OTel GenAI registry `gen_ai.usage.reasoning.output_tokens`）：该值 SHOULD 已包含在
/// [`ATTR_GEN_AI_USAGE_OUTPUT_TOKENS`] 之内（`output_tokens` 含思考 token，禁止二次相加）。
/// 由 `llm_usage_detail_attributes` 在有值时产出；缺失 ⇒ **不得输出该键**。
///
/// ADR 0055（探针实测）：Langfuse 把该键**独立叠加**在 `output` 之上并计入 `usage.total`，
/// 与 semconv「已包含于 output」相矛盾 ⇒ 用 semconv 键名会让每次调用的 total 多出思考 token
/// （探针 A 组：input 1000 + output 200 + reasoning 50 ⇒ total 1250，正确值应为 1200）。
/// 故键名改为**非** `gen_ai.usage.` 前缀的 `llm.reasoning.output_tokens`：仍留档在 span 属性里，
/// 不再污染 `usage.total`。
pub const ATTR_GEN_AI_USAGE_REASONING_TOKENS: &str = "llm.reasoning.output_tokens";

/// 缓存命中输入 token 数（wave-51 C3 契约键；**semconv 标准名**）。
///
/// semconv 口径（OTel GenAI registry `gen_ai.usage.cache_read.input_tokens`）：该值 SHOULD 已包含在
/// [`ATTR_GEN_AI_USAGE_INPUT_TOKENS`] 之内（`input_tokens` 含缓存命中 token）。
/// Langfuse ingest 会从 `input_tokens` 减本值、从 `output_tokens` 减思考值以避免重复计费
/// ⇒ 仅当上游 `input_tokens` **确实包含**缓存命中时才允许上报（协议门控见契约 PA51-C3-T6）。
pub const ATTR_GEN_AI_USAGE_CACHED_INPUT_TOKENS: &str = "gen_ai.usage.cache_read.input_tokens";

/// 模型生成速度（t/s）。
pub const ATTR_GEN_AI_SPEED_TOKENS_PER_SECOND: &str = "gen_ai.speed.tokens_per_second";

/// 上下文窗口总大小（tokens）。
///
/// ADR 0055：键名**必须**避开 `gen_ai.usage.` 前缀。Langfuse OTel ingest 会把
/// `gen_ai.usage.*` 下的**每一个数值键**都并入 observation 的 `usageDetails` 并求和成
/// `usage.total`，因此窗口容量（如 1,000,000）一旦挂在该前缀下，会把每次调用的 token
/// 总量抬高约 100 万（实测 trace `f47fd028`：`total=1,007,675`，真实约 7,675）。
/// 窗口容量是**容量**不是**用量**，故改用本仓自有 `llm.context.*` 维度。
pub const ATTR_GEN_AI_USAGE_CONTEXT_WINDOW: &str = "llm.context.window_tokens";

/// 上下文使用比例（0.0 ~ 1.0）。
///
/// ADR 0055：同上，比例是派生指标而非用量，禁止落在 `gen_ai.usage.` 前缀下。
pub const ATTR_GEN_AI_USAGE_CONTEXT_RATIO: &str = "llm.context.ratio";

/// 前缀缓存命中率（0.0 ~ 1.0）：`cached_input_tokens / input_tokens`（ADR 0055 P1-5）。
///
/// 存在理由：真实 trace `f47fd028` / `a1751e1b` 均在同一轮第 7 次调用出现
/// `cache_read=0` 且 ttft 从 ~7s 跳到 17.5s（整段前缀重算）。客户端侧同一轮内
/// system / history 前缀是字节稳定的（volatile 段位置固定在历史之后，`current_date` 只到日），
/// 因此该断崖属**上游侧**缓存失效；本键把它变成可直接查询/告警的派生指标。
pub const ATTR_LLM_CONTEXT_CACHE_HIT_RATIO: &str = "llm.context.cache_hit_ratio";

/// 稳定前缀内容（`ProviderRequestObservation.stable_prefix_text`）的 16 位小写 SHA-256 十六进制指纹。
///
/// 非 PII、低基数：用于跨 turn / 跨 hop 归因缓存命中断崖是「客户端前缀漂移」还是「上游路由/驱逐」；
/// 前缀为空时不输出该键（ADR 0055：避开 `gen_ai.usage.*`）。
pub const ATTR_LLM_CONTEXT_STABLE_PREFIX_HASH: &str = "llm.context.stable_prefix_hash";

/// 本次请求检测到的客户端前缀变更原因列表（逗号拼接的 `snake_case` 枚举名，空则不输出）。
///
/// 与 [`ATTR_LLM_CONTEXT_STABLE_PREFIX_HASH`] 联合使用，可在 Langfuse 直接区分上游驱逐与客户端变更。
pub const ATTR_LLM_CONTEXT_PREFIX_MUTATION_REASONS: &str = "llm.context.prefix_mutation_reasons";

/// 本次请求是否携带非空 `prompt_cache_key`（Bool，不含任何 session_id 原文）。
pub const ATTR_LLM_CONTEXT_PROMPT_CACHE_KEY_PRESENT: &str = "llm.context.prompt_cache_key_present";

/// Langfuse trace release：与 `service.version` 同值（ADR 0055）。
///
/// 现状缺口：真实 trace `f47fd028` 的 `version=0.1.167` 但 `release=null`——Langfuse 只从
/// `service.version` 资源属性填 `version`，`release` 需 span 属性显式给出，导致按发布线筛选失效。
pub const ATTR_LANGFUSE_RELEASE: &str = "langfuse.release";

/// 整轮综合生成速度（t/s）。
pub const ATTR_AGENT_TURN_SPEED_TOKENS_PER_SECOND: &str = "agent.turn.speed.tokens_per_second";

/// 单次 LLM 调用成本（USD，f64）。Wave-5 K4：未知模型/门禁关闭时**不输出该键**。
pub const ATTR_GEN_AI_COST_USD: &str = "gen_ai.cost.usd";

/// Wave-7 G5：治理决策 span 名（宏观调度入口，唯一允许的治理 span）。
pub const SPAN_GOVERNANCE_DECIDE: &str = "governance.decide";

/// 治理 span 属性白名单（G5.1；**严禁**扩展为金额/阈值等动态数字）。
pub const ATTR_GOVERNANCE_WINDOW: &str = "governance.window";
pub const ATTR_GOVERNANCE_DECISION: &str = "governance.decision";
pub const ATTR_GOVERNANCE_REASON: &str = "governance.reason";
pub const ATTR_GOVERNANCE_POLICY_VERSION: &str = "governance.policy_version";
pub const ATTR_GOVERNANCE_UNPRICED_TURNS: &str = "governance.unpriced_turns";

/// 整轮 turn 聚合成本（USD，f64）。Wave-5 K4：无有效计价时**不输出该键**（严禁写 0.0）。
pub const ATTR_AGENT_TURN_COST_USD: &str = "agent.turn.cost.usd";

// --------------------- 属性键（wave-54 C1/C2：per-call 真值 + turn 速度唯一口径）
//
// 契约来源：`.dev-team/contract-matrix-wave54.md` §1 C1/C2（Lead 冻结，只读）。
// 命名：`llm.call.*` 属 pony-agent 自有 per-call 维度（OTel GenAI semconv 未定义该组键，
// 故**不是** semconv 标准键），`agent.usage.*` / `agent.turn.*` 沿用既有自有维度前缀；
// 与语义轨 `gen_ai.*` 并存（`gen_ai.speed.tokens_per_second` 语义不变）。
// 通用纪律：键不存在即「未知」，**严禁**写 0/空串占位。

/// 单次 provider 调用耗时（毫秒，I64）；wave-54 C1，与 `ProviderCallCacheRecord.turnDurationMs`
/// 同窗口；`None` ⇒ 不输出该键。
pub const ATTR_LLM_CALL_DURATION_MS: &str = "llm.call.duration_ms";
/// B135：被排除出 `llm.call.duration_ms` 的重试等待（失败 attempt + 退避 sleep）。
/// 只在真的发生过重试时输出；`duration_ms + retry.wait_ms` 即外层总耗时。
pub const ATTR_LLM_RETRY_WAIT_MS: &str = "llm.retry.wait_ms";

/// 单次 provider 调用首包耗时（毫秒，I64）；wave-54 C1，**仅** `Some` 时输出
/// （buffered/无首包 ⇒ 键不存在）。
pub const ATTR_LLM_CALL_TTFT_MS: &str = "llm.call.ttft_ms";

/// 单次 provider 调用生成耗时（毫秒，I64）；wave-54 C1，`= duration - ttft`
/// （当且仅当 ttft 存在且 `duration > ttft`），否则 `= duration`。
pub const ATTR_LLM_CALL_GENERATION_MS: &str = "llm.call.generation_ms";

/// usage 来源（字符串，`provider` | `estimated_chars`）；wave-54 C1/C3，
/// 未记录 usage ⇒ 键不存在（估算值不得冒充真值）。
pub const ATTR_AGENT_USAGE_ORIGIN: &str = "agent.usage.origin";

/// 单次 `llm.chat` 请求的组装模式（字符串，`initial` | `tool_followup` | `tool_recovery`）。
///
/// 为什么需要它：恢复/重建类请求此前与普通 follow-up 在 trace 上**完全不可区分**——
/// 生产事故（trace `38590d52…`）里末轮请求 input 从 18896 掉到 2311、cache_read=0，
/// 只能靠 token 断崖反推「上下文被换掉了」。本键让「这条请求是不是重建过的」可直接查询。
pub const ATTR_LLM_REQUEST_MODE: &str = "llm.request.mode";

/// 单次请求实际发出的消息条数（I64；native transcript 优先，否则取分层 input 条数）。
///
/// 与 [`ATTR_LLM_REQUEST_MODE`] 联合使用：同轮相邻请求的条数/前缀发生跳变即为上下文重建信号。
pub const ATTR_LLM_REQUEST_MESSAGES: &str = "llm.request.messages";

/// 请求首条消息是否为 system 前缀（Bool）。
///
/// 上下文塌陷的最强指纹：`false` 表示本次调用在**没有 system prompt**的情况下发生
/// （历史缺陷 `38590d52…` 的最终回答正是如此）。
pub const ATTR_LLM_REQUEST_SYSTEM_PREFIX: &str = "llm.request.system_prefix";

/// 单次 `llm.chat` 的实际传输方式（字符串，`stream` | `buffered`）。
///
/// 为什么需要它：`llm.request.mode` 只表达「请求在轮次里的角色」（initial / tool_followup /
/// tool_recovery），对流式与缓冲请求都写 `tool_followup` ⇒ 下游无法区分「批量请求本就
/// 没有首包」与「流式首包测量丢包」（r2-dim1 L3：18/18 无首包调用全部无口径）。
/// 本键让「无 `llm.call.ttft_ms`」成为可归因事实，而不是测量空洞。
pub const ATTR_LLM_REQUEST_TRANSPORT: &str = "llm.request.transport";

/// 传输方式取值：流式（SSE/chunked，有首包）。
pub const LLM_REQUEST_TRANSPORT_STREAM: &str = "stream";

/// 传输方式取值：缓冲（一次性 HTTP 响应，无首包语义）。
pub const LLM_REQUEST_TRANSPORT_BUFFERED: &str = "buffered";

/// turn 速度口径标记（字符串）；取值 `stream_decode` | `end_to_end`
/// （[`pony_protocol::speed::TurnSpeedBasis::as_str`]，I10）。无速度 ⇒ 该键**不输出**。
pub const ATTR_AGENT_TURN_SPEED_BASIS: &str = "agent.turn.speed.basis";

/// turn 级耗时（毫秒，I64）；wave-54 C2，`None` ⇒ 不输出该键。
pub const ATTR_AGENT_TURN_DURATION_MS: &str = "agent.turn.duration_ms";

/// turn 级 TTFT（毫秒，I64）；wave-54 C2 语义为「首个带 ttft 的 per-call 值」（不跨 hop 采样），
/// `None` ⇒ 不输出该键。
pub const ATTR_AGENT_TURN_TTFT_MS: &str = "agent.turn.ttft_ms";

/// turn 内已完成调用数（I64）；wave-54 C2，`None` ⇒ 不输出该键。
pub const ATTR_AGENT_TURN_CALLS: &str = "agent.turn.calls";

/// 模型供应商展示名（wave-53 C3，如 `PonyLlm`）：与枚举化的 [`ATTR_GEN_AI_SYSTEM`] 并存。
pub const ATTR_GEN_AI_PROVIDER_NAME: &str = "gen_ai.provider.name";

/// 工具名（如 `bash`）。
pub const ATTR_GEN_AI_TOOL_NAME: &str = "gen_ai.tool.name";

/// 模型侧工具调用 id（wave-53 C6）：有值才输出，缺失**不输出该键**。
pub const ATTR_GEN_AI_TOOL_CALL_ID: &str = "gen_ai.tool.call.id";

/// 操作名；turn root span 上的取值恒为 [`OPERATION_AGENT_TURN`]。
pub const ATTR_GEN_AI_OPERATION_NAME: &str = "gen_ai.operation.name";

// ------------------------------------------------------- 属性键（Langfuse 语义轨）

/// Langfuse 会话 id：同一会话的多轮 turn 聚合到一条 Langfuse session。
pub const ATTR_LANGFUSE_SESSION_ID: &str = "langfuse.session.id";
/// 子 turn（teammate/subagent）所属会话 id；避免覆写父 trace 的 `langfuse.session.id`。
pub const ATTR_PONY_CHILD_SESSION_ID: &str = "pony.child_session.id";
/// P0 专项 3 (3-M2)：`agent.session.compact` 的父上下文归属（`"turn"` | `"none"`）。
pub const ATTR_COMPACT_PARENT: &str = "pony.compact.parent";
/// P0 专项 3 (3-M2)：`agent.session.compact` 的终态结果（`"compacted"` | `"skipped"` | `"failed"`）。
pub const ATTR_COMPACT_OUTCOME: &str = "pony.compact.outcome";
/// P0 专项 3 (3-M2)：`agent.session.compact` 的脱敏/截断原因摘要。
pub const ATTR_COMPACT_REASON: &str = "pony.compact.reason";

/// Langfuse 用户 id：有则带，无则**不输出该键**。
pub const ATTR_LANGFUSE_USER_ID: &str = "langfuse.user.id";

/// Langfuse trace 名：turn 级展示名。
pub const ATTR_LANGFUSE_TRACE_NAME: &str = "langfuse.trace.name";

/// Langfuse observation 类型；工具 span 固定取 [`OBSERVATION_TYPE_TOOL`]。
pub const ATTR_LANGFUSE_OBSERVATION_TYPE: &str = "langfuse.observation.type";

/// P0-1：工具 span 的入参预览（脱敏 + 截断后）。仅当采集开关开启且输入非 `None` 时输出。
pub const ATTR_LANGFUSE_OBSERVATION_INPUT: &str = "langfuse.observation.input";

/// P0-1：工具 span 的结果预览（脱敏 + 截断后）。仅当采集开关开启且输入非 `None` 时输出。
pub const ATTR_LANGFUSE_OBSERVATION_OUTPUT: &str = "langfuse.observation.output";

/// P0-1：工具 span payload 采集开关（**默认开启**，opt-out）。
///
/// 取 `0`/`false`/`off`/`no`（trim + 大小写不敏感）关闭；未识别值回落默认并 warn
/// （与 `PONY_AGENT_RUN_PROMOTE_ON_TIMEOUT` 同一口径）。关闭时只影响
/// [`ATTR_LANGFUSE_OBSERVATION_INPUT`] / [`ATTR_LANGFUSE_OBSERVATION_OUTPUT`] 两个键，
/// 既有 span 属性（`gen_ai.tool.name` 等）一律不受影响。
pub const ENV_CAPTURE_TOOL_PAYLOADS: &str = "PONY_OTEL_CAPTURE_TOOL_PAYLOADS";

/// P0-1：单个预览字段的字节上限（脱敏后、含截断标记）。
pub const TOOL_PAYLOAD_PREVIEW_LIMIT_BYTES: usize = 2 * 1024;

/// P0-1：LLM / Turn span 单个预览字段的字节上限（4096 字节 = 4KB，脱敏后、含截断标记）。
pub const LLM_PAYLOAD_PREVIEW_LIMIT_BYTES: usize = 4 * 1024;

/// P0-1：截断标记（LLM 预览追加在末尾，工具预览置于首尾保留段之间）。
pub(super) const TOOL_PAYLOAD_TRUNCATION_MARKER: &str = "…[truncated]";

/// P0-1：LLM / Turn payload 采集开关环境变量（契约定义：默认开启，opt-out）。
pub const ENV_CAPTURE_LLM_PAYLOADS: &str = "PONY_AGENT_CAPTURE_LLM_PAYLOADS";

/// Langfuse observation 模型名：与 [`ATTR_GEN_AI_REQUEST_MODEL`] 同值双写。
pub const ATTR_LANGFUSE_OBSERVATION_MODEL_NAME: &str = "langfuse.observation.model.name";

/// Langfuse 语义轨成本三分量（wave-53 C1）：值为**单行 JSON 字符串**，
/// 键只允许 `input` / `output` / `total`（各自有值才出现）；无有效总额时**不输出该键**。
pub const ATTR_LANGFUSE_OBSERVATION_COST_DETAILS: &str = "langfuse.observation.cost_details";

/// Langfuse 顶层 Trace 输入（与 `langfuse.observation.input` 同源脱敏截断）。
pub const ATTR_LANGFUSE_TRACE_INPUT: &str = "langfuse.trace.input";

/// Langfuse 顶层 Trace 输出（与 `langfuse.observation.output` 同源脱敏截断）。
pub const ATTR_LANGFUSE_TRACE_OUTPUT: &str = "langfuse.trace.output";

/// Langfuse Trace 标签数组（如端形态 `surface:desktop`）。
pub const ATTR_LANGFUSE_TRACE_TAGS: &str = "langfuse.trace.tags";

/// Langfuse 原生流式首包 UTC 时间戳（RFC3339 毫秒精度）。
pub const ATTR_LANGFUSE_OBSERVATION_COMPLETION_START_TIME: &str =
    "langfuse.observation.completion_start_time";

/// Langfuse 原生细分用量 JSON（供 Anthropic 等与 OTel semconv 扣减逻辑不同的协议精准上报）。
pub const ATTR_LANGFUSE_OBSERVATION_USAGE_DETAILS: &str = "langfuse.observation.usage_details";
/// Langfuse 观测级别（`DEBUG` | `DEFAULT` | `WARNING` | `ERROR`）；用于表达非致命工具降级告警而不污染 Tempo 错误率。
pub const ATTR_LANGFUSE_OBSERVATION_LEVEL: &str = "langfuse.observation.level";
/// Langfuse WARNING 观测级别取值。
pub const LANGFUSE_LEVEL_WARNING: &str = "WARNING";
/// Langfuse 观测用途元数据（对齐 deepseek-harness `delivery.purpose`），在不破坏 `gen_ai.operation.name="chat"` 的前提下区分 compaction 等辅助调用。
pub const ATTR_LANGFUSE_OBSERVATION_METADATA_PURPOSE: &str = "langfuse.observation.metadata.purpose";

// ------------------------------------------------------- 属性键（pony-agent 自有维度）

/// turn 标识，用于 Langfuse 侧与本地会话记录的互跳。
pub const ATTR_AGENT_TURN_ID: &str = "agent.turn.id";

/// turn 在会话内的序号（0-based）。
pub const ATTR_AGENT_TURN_SEQUENCE: &str = "agent.turn.sequence";

/// turn 终态相位（如 `completed` / `failed` / `cancelled`）。
pub const ATTR_AGENT_TURN_PHASE: &str = "agent.turn.phase";

/// P0-3：失败轮的**归因说明**（如 `tool_failed: timeout`）。仅当有非空白原因时输出，值走
/// [`crate::ponysentry::sanitize`]；成功/取消轮不输出该键。
pub const ATTR_AGENT_TURN_FAILED_REASON: &str = "agent.turn.failed_reason";

/// r3-dim3 F1：provider 本地回退原因（如 `provider_followup_failed: ...`）；经脱敏截断后输出。
pub const ATTR_AGENT_TURN_FALLBACK_REASON: &str = "agent.turn.fallback_reason";

/// turn 终态错误聚合结论（PA-154 / r1-dim6 F3）：**仅**本轮聚合到子 span 错误时输出。
///
/// 值域（r1-dim6 F3 起为单值语义，同一轮只出一个结局）：
/// - `error`：轮次未正常收尾（`phase != completed` 且聚合到子 span 错误）；
/// - `degraded`：`phase == completed` 但存在工具失败（降级完成，与
///   [`ATTR_AGENT_TURN_DEGRADED`] 同源同值域；根 span `Status` 仍为 error）。
///
/// 全成功轮次**不输出该键**（保持「有 = 有错」的单义语义，避免污染失败率看板）。
pub const ATTR_AGENT_TURN_OUTCOME: &str = "agent.turn.outcome";

/// [`ATTR_AGENT_TURN_OUTCOME`] 取值：轮次失败（未正常收尾）。
pub const TURN_OUTCOME_ERROR: &str = "error";

/// [`ATTR_AGENT_TURN_OUTCOME`] 取值：降级完成（正常收尾但有工具失败或 provider 回退）。
pub const TURN_OUTCOME_DEGRADED: &str = "degraded";

/// [`ATTR_AGENT_TURN_OUTCOME`] 取值：宿主有界执行超时（`headless.timeout` span 终态）。
pub const TURN_OUTCOME_TIMEOUT: &str = "timeout";

/// 工具执行状态（如 `success` / `failed`）。
pub const ATTR_AGENT_TOOL_STATUS: &str = "agent.tool.status";

/// 本轮是否存在「已完成但有工具失败」的降级语义（wave-53 C4，Bool）。
///
/// 语义：仅当 `phase == "completed"` 且工具失败计数 > 0 时输出 `true`；
/// 其余相位（error/aborted 等）**不输出**该键（错误语义仍由 outcome/status 表达）。
pub const ATTR_AGENT_TURN_DEGRADED: &str = "agent.turn.degraded";

/// 本轮工具失败次数（wave-53 C4，I64）；计数为 0 时**不输出该键**。
pub const ATTR_AGENT_TURN_TOOL_FAILURES: &str = "agent.turn.tool_failures";

/// 「本轮是否已计价」显式标记（wave-53 C2，Bool）。
///
/// 语义：记录过成本 ⇒ `true`；只记录 usage 未记成本 ⇒ `false`；两者都没记录 ⇒ 不输出。
pub const ATTR_PONY_COST_PRICED: &str = "pony.cost.priced";

/// 工具执行耗时（毫秒整数）。
pub const ATTR_AGENT_TOOL_DURATION_MS: &str = "agent.tool.duration_ms";

/// 工具错误摘要：有则带，无则**不输出该键**。
pub const ATTR_AGENT_TOOL_ERROR: &str = "agent.tool.error";

/// turn root span 上 `gen_ai.operation.name` 的取值（与 span 名同字面量）。
pub const OPERATION_AGENT_TURN: &str = "agent.turn";

/// 工具 span 上 `langfuse.observation.type` 的取值。
pub const OBSERVATION_TYPE_TOOL: &str = "tool";

// ------------------------------------------------------------- 缺省值与环境变量（D3）

/// 集群内 collector 的 OTLP/HTTP 端点常量（4318 端口）。
///
/// Wave-4 C1.4：桌面端**内置缺省**端点已改为公网 [`DEFAULT_PUBLIC_ENDPOINT`]；本常量保留为
/// 「集群内直连」的显式取值（供测试/运维按需经 env 覆盖），**不再**是 `OtelConfig::default`
/// 的取值。历史冻结断言（`otel_trace_migration_test.rs` D3 缺省值扫描）逐字锁定本常量，故不改值。
pub const DEFAULT_ENDPOINT: &str = "http://otel-collector.observability.svc.cluster.local:4318";

/// 桌面端内置缺省 OTLP/HTTP 端点（公网 edge，Wave-4 C1.4）。
///
/// 语义：`settings` 与 `env` 均未提供端点时的最终回落值；端点补齐 `/v1/traces` 由导出层负责。
pub const DEFAULT_PUBLIC_ENDPOINT: &str = "https://otel.ponyjob.top";

/// `service.name` 资源属性缺省值。
pub const DEFAULT_SERVICE_NAME: &str = "pony-agent";

/// 采样率缺省值：桌面端属显式授权 + 单机低频场景，缺省全采。
pub const DEFAULT_SAMPLING_RATIO: f64 = 1.0;

/// 端点覆盖用环境变量名；优先级高于 [`DEFAULT_ENDPOINT`]。
pub const ENV_OTLP_ENDPOINT: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";

/// 服务名覆盖用环境变量名。
pub const ENV_SERVICE_NAME: &str = "OTEL_SERVICE_NAME";

/// 采样率覆盖用环境变量名。
pub const ENV_SAMPLER_ARG: &str = "OTEL_TRACES_SAMPLER_ARG";

/// 公网 OTLP 端点鉴权 token 的环境变量名；仅作为 header 注入，不落盘、不入库。
pub const ENV_PONY_OTEL_TOKEN: &str = "PONY_OTEL_TOKEN";

/// `service.version` resource 属性的进程 env 覆盖名（PA-153）；trim 后非空即覆盖默认值。
pub const ENV_PONY_OTEL_SERVICE_VERSION: &str = "PONY_OTEL_SERVICE_VERSION";

/// `deployment.environment` resource 属性的进程 env 覆盖名（PA-153）；trim 后非空即覆盖默认值。
pub const ENV_PONY_OTEL_ENVIRONMENT: &str = "PONY_OTEL_ENVIRONMENT";

/// 探针自报标记环境变量名（O4 探针隔离）；取值为 `1` / `true` / `probe` 时 resource 自动声明 `pony.probe=true`。
pub const ENV_PONY_OTEL_PROBE: &str = "PONY_OTEL_PROBE";

/// Langfuse `langfuse.user.id` 属性覆盖环境变量名（PA-163）；trim 后非空即注入 root span。
pub const ENV_PONY_OTEL_USER_ID: &str = "PONY_OTEL_USER_ID";

// ------------------------------------------------------ resource 归因键（PA-153 / O4）
//
// 归因维度只在 resource 层表达（span 属性不动）；键名取自 OTel resource 语义约定。

/// resource 语义约定键：服务版本（缺省 = 本 crate 的 `CARGO_PKG_VERSION`）。
pub const RESOURCE_SERVICE_VERSION: &str = "service.version";

/// resource 语义约定键：部署环境（缺省按构建档位推导，见 `default_deployment_environment`）。
pub const RESOURCE_DEPLOYMENT_ENVIRONMENT: &str = "deployment.environment";

/// resource 语义约定键：探针隔离标记（集群边缘 edge 探针隔离契约源侧自报）。
pub const RESOURCE_PONY_PROBE: &str = "pony.probe";

/// resource 语义约定键：上报客户端归因标记（区分真实设备与边缘探针）。
pub const RESOURCE_INGEST_CLIENT_KIND: &str = "ingest.client.kind";

/// resource 语义约定键：跨路径稳定产品名。
///
/// 契约依据：公网 edge 会把 `service.name` 改写为 `desktop-client`（原值放入 `client.service.name`），
/// 但不会改写带 `pony.` 前缀的语义约定属性（skill 契约 §1.0）。因此 `pony.app.name`
/// 是两条接入路径（内网直连 collector 与公网 edge）唯一保持一致的跨路径检索键。
pub const RESOURCE_PONY_APP_NAME: &str = "pony.app.name";

/// 产品稳定名。
pub const PONY_APP_NAME: &str = "pony-agent";

/// 客户端归因标记取值：真实设备客户端。
pub const INGEST_CLIENT_KIND_DEVICE: &str = "device";

/// 客户端归因标记取值：边缘探针。
pub const INGEST_CLIENT_KIND_PROBE: &str = "probe";

/// debug 构建的默认部署环境取值。
pub const ENVIRONMENT_DEVELOPMENT: &str = "development";

/// release 构建的默认部署环境取值。
pub const ENVIRONMENT_PRODUCTION: &str = "production";

/// 构建期烧录的准入 token 的 env 名（`option_env!` 读取，仅 release 工作流注入）。
///
/// 为什么需要它：桌面端此前**没有任何 token 分发通道** —— 用户必须在 Settings 里手填
/// 公网 edge 的 OTel token，没填就静默 401、trace 全丢（实测：24h 零 trace，而同期探针正常）。
/// 与 PonySentry 的构建期烧录（ADR 0037）同款取舍：安装包内嵌 token，用户零配置。
/// 优先级最低（settings > env > 构建期），因此用户/运维仍可覆盖或吊销为本地值。
pub const ENV_PONY_OTEL_BUILD_TOKEN: &str = "PONY_OTEL_BUILD_TOKEN";

/// 构建期烧录值（未注入时为 `None`；本地 `cargo build` 恒为 None）。
pub(super) fn build_time_otel_token() -> Option<&'static str> {
    option_env!("PONY_OTEL_BUILD_TOKEN")
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// 鉴权 header 名（token 值由 [`ENV_PONY_OTEL_TOKEN`] 注入）。
pub const AUTH_HEADER_NAME: &str = "authorization";

// ---------------------------------------------------------------------- 中性值类型

/// 属性值的中性表示：调用方/测试只与本类型交互，不感知 OTel `Value`。
#[derive(Clone, Debug, PartialEq)]
pub enum AttrValue {
    /// 字符串属性。
    Str(String),
    /// 有符号整数属性（token 数、耗时毫秒等）。
    I64(i64),
    /// 浮点属性（采样率、比率等）。
    F64(f64),
    /// 布尔属性。
    Bool(bool),
}

/// turn root span 的属性映射输入。
#[derive(Clone, Debug, PartialEq)]
pub struct TurnSpanInput {
    /// 会话 id，映射到 [`ATTR_LANGFUSE_SESSION_ID`]。
    pub session_id: String,
    /// 用户 id；`None` 时不得输出 [`ATTR_LANGFUSE_USER_ID`]。
    pub user_id: Option<String>,
    /// turn id，映射到 [`ATTR_AGENT_TURN_ID`]。
    pub turn_id: String,
    /// 会话内 turn 序号，映射到 [`ATTR_AGENT_TURN_SEQUENCE`]。
    pub sequence: u64,
    /// turn 终态相位，映射到 [`ATTR_AGENT_TURN_PHASE`]。
    pub phase: String,
    /// P0-3：失败轮归因（`None`/全空白 ⇒ **不输出** [`ATTR_AGENT_TURN_FAILED_REASON`]）。
    pub failed_reason: Option<String>,
    /// P0-1：用户输入 Prompt 预览（`None` ⇒ 不输出 `gen_ai.prompt` 与 `langfuse.observation.input`）。
    pub prompt_preview: Option<String>,
    /// P0-1：最终输出 Response 预览（`None` ⇒ 不输出 `gen_ai.completion` 与 `langfuse.observation.output`）。
    pub response_preview: Option<String>,
}

/// LLM 子 span 的属性映射输入。
#[derive(Clone, Debug, PartialEq)]
pub struct LlmSpanInput {
    /// 供应商种类，映射到 [`ATTR_GEN_AI_SYSTEM`]（语义轨路由谓词）。
    pub provider_kind: String,
    /// 模型名；`None` 时不得输出模型相关属性。
    pub model: Option<String>,
    /// 输入 token 数；`None` 时不得输出 [`ATTR_GEN_AI_USAGE_INPUT_TOKENS`]。
    pub input_tokens: Option<u64>,
    /// 输出 token 数；`None` 时不得输出 [`ATTR_GEN_AI_USAGE_OUTPUT_TOKENS`]。
    pub output_tokens: Option<u64>,
    /// 操作名，映射到 [`ATTR_GEN_AI_OPERATION_NAME`]。
    pub operation: String,
    /// P0-1：输入 Prompt 预览（`None` ⇒ 不输出 `gen_ai.prompt` 与 `langfuse.observation.input`）。
    pub prompt_preview: Option<String>,
    /// P0-1：输出 Completion 预览（`None` ⇒ 不输出 `gen_ai.completion` 与 `langfuse.observation.output`）。
    pub completion_preview: Option<String>,
}

/// 工具子 span 的属性映射输入。
#[derive(Clone, Debug, PartialEq)]
pub struct ToolSpanInput {
    /// 工具名，映射到 [`ATTR_GEN_AI_TOOL_NAME`]。
    pub tool_name: String,
    /// 执行状态，映射到 [`ATTR_AGENT_TOOL_STATUS`]。
    pub status: String,
    /// 耗时毫秒；`None` 时不得输出 [`ATTR_AGENT_TOOL_DURATION_MS`]。
    pub duration_ms: Option<u64>,
    /// 错误摘要；`None` 时不得输出 [`ATTR_AGENT_TOOL_ERROR`]。
    pub error: Option<String>,
    /// P0-1：入参预览（调用方传原始串即可；本模块内统一脱敏 + 截断）。
    /// `None` ⇒ **不输出** [`ATTR_LANGFUSE_OBSERVATION_INPUT`]（禁止空串占位）。
    pub args_preview: Option<String>,
    /// P0-1：结果预览（同上）。`None` ⇒ 不输出 [`ATTR_LANGFUSE_OBSERVATION_OUTPUT`]。
    pub result_preview: Option<String>,
}

/// `agent.turn` span 在 trace 中的层级（根 turn 才写 `langfuse.trace.input/output`，子 turn 仅写 observation）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnTraceScope {
    Root,
    Child,
}

impl TurnTraceScope {
    pub(crate) const fn is_root(self) -> bool {
        matches!(self, Self::Root)
    }
}
