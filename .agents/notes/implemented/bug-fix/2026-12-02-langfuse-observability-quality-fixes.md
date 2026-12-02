# Agent Note: Langfuse OTLP 链路缺陷修复与语义/传输优化（B1796205593279）

Status: implemented

## Problem

排查本仓 OTLP → Collector → Tempo / Langfuse 接入并核查线上近期 trace / generation / tool 样本后，确认存在 6 处行为缺陷与 6 处可观测性盲区：

1. **正文与归因缺失**：`llm.chat` 与 `agent.turn` 的预览纯函数虽有单测，但生产调用点（`turn_flow.rs`、`turn_sync.rs`、`turn_stream.rs`）硬编码传 `None`，导致 Langfuse 中 0/30 trace 与 0/50 generation 存在 input/output；同时 `agent.turn` 未写入 `langfuse.trace.tags`、`PONY_OTEL_USER_ID` 与预览开关未在 `.env.example` 完整说明。
2. **Ask 挂起误报为错误**：`Ask` 交互暂停（`control_outcome_pending`）在工具 span 被记为失败且拉高 `tool_failures`、把 `agent.turn` 标成 `outcome=error` 与 `Status::error`。
3. **LLM 失败与无 usage 路径丢耗时与错误态**：`provider_*` 调用失败或响应缺 `token_usage` 时，不记录 `llm.call.duration_ms`、不置 `Status::error`，也不向 `agent.turn` 聚合 `llm_failed`。
4. **工具错误脱敏旁路与桌面退出重复**：`finish_pending_tool_span` 与 backdate 错误状态写入了未经过 `ponysentry::sanitize` 的错误文本；桌面端 `src-tauri/src/lib.rs` 另起 `EXIT_FLUSH_DONE` 重复实现 `otel::flush_on_exit`；`save_app_settings` 未热重载 OTel exporter。
5. **手动上传回执与子树残缺**：`force_export_session_trace` 在全局开关关闭时返回陈旧 `record.trace_id`（常为 `None`），且只导孤立根 span（丢 `llm.chat` / `tool.call` 子树、`langfuse.release`、`user.id` 与 `cost_usd`）。
6. **Anthropic 缓存、原生 TTFT、免费模型计价与远端压缩/巡检盲区**：流式调用未写原生 `langfuse.observation.completion_start_time`；Anthropic 受 `PA51-C3-T6` 限制未报 `gen_ai.usage.cache_read.input_tokens` 导致细粒度缓存用量与 `llm.context.cache_hit_ratio` 缺失；显式 `*-free` 模型未被识别为 `$0` 计价；远端 OTLP HTTP 未启用 gzip；`scripts/observability/check-langfuse.sh` 未对齐 `--since` 的 `fromTimestamp`、Tempo TraceQL 过滤谓词匹配 `span.langfuse.trace.id != ""` 且未兜底读取 `kubectl` secret。

## Decision

分三批次完成全链路修复与优化（核心逻辑下沉 `crates/pony-observability/src/otel/` 与 `crates/pony-agent-core/src/agent/`，保持 `turn_flow.rs` / `turn_sync.rs` / `otel/mod.rs` 规模受控）：

1. **预览、状态与脱敏闭环**（`crates/pony-agent-core/src/agent/{turn_flow_otel.rs,turn_flow.rs,runtime/otel_bridge.rs,runtime/turn_sync.rs,runtime/turn_stream.rs}` 与 `crates/pony-observability/src/otel/{constants.rs,span_attrs.rs,span_guards.rs,mod.rs}`）：
   - 统一经 `start_llm_span_for_request` / `finish_llm_span_decision` / `finish_llm_span_response` 记录 Prompt/Completion 预览、失败 `Status::error`、`llm_failed` 聚合、耗时与原生流式 `langfuse.observation.completion_start_time`。
   - 新增 `tool_error_kind_is_suspended` 识别 `control_outcome_pending` 为中性 `suspended`（不计 `tool_failures`、不置 `Status::error`）；pending 与 backdate 工具错误统一过 `ponysentry::sanitize`。
   - `TurnTraceGuard::drop` 在受控开关下写入 `gen_ai.*`、`langfuse.observation.*` 与 `langfuse.trace.input/output`（不修改 `turn_span_attributes` 既有返回键集以维持冻结白名单兼容）。
2. **手动重放、巡检、Anthropic 缓存与远端 gzip**（`crates/pony-observability/src/otel/{export_replay.rs,gzip_client.rs}`、`scripts/observability/check-langfuse.sh`）：
   - 将 `force_export_session_trace` 抽入 `export_replay.rs`，返回新根 span 的 `sampled_trace_id`，补齐属性与 `llm.chat` / 顶层 `tool.call` 子树重放，并按总 span 数切块且遵守 3000ms 总刷新预算。
   - 新增 `LlmSpanGuard::record_anthropic_cache_usage`，在不违背 `PA51-C3-T6`（不输出 `gen_ai.usage.cache_read.input_tokens`）前提下写入 `langfuse.observation.usage_details` JSON 与归一化 `llm.context.cache_hit_ratio`。
   - 新增 `GzipReqwestClient`（仅在 `is_remote_endpoint` 为真时挂载 `.with_http_client`，回环端点维持未压缩 protobuf）；更新 `check-langfuse.sh` 增加 `fromTimestamp`、正确 TraceQL 谓词与 `kubectl` secret 兜底。
3. **表面标签、桌面热重载、免费模型计价与退出收口**（`src-tauri/src/{lib.rs,commands/settings.rs}`、`crates/pony-tui/src/tui/cli_commands.rs`、`crates/pony-cli/src/main.rs`、`crates/pony-protocol/src/cost.rs`、`.env.example`）：
   - 新增 `otel::set_client_surface` 并在 `desktop` / `tui` / `cli` 启动注册，对根 span 输出 `langfuse.trace.tags = ["surface:<surface>"]`。
   - `save_app_settings` 引入 `AppHandle`，当 `otel_settings_snapshot()` 变更时调用 `shutdown()` + `init_with_service_version(...)` 热重载。
   - `cost::pricing_for` 对带非空前缀的显式 `-free` 模型返回 `$0.0` `ModelPricing`；桌面端 `flush_otel_on_exit` 收口委托 `otel::flush_on_exit`；`.env.example` 补齐已登记可观测性变量说明。

## Alternatives considered

- **直接向 `turn_span_attributes` 追加 `langfuse.trace.input/output` 与 `anthropic` 的 `gen_ai.usage.cache_read.input_tokens`**：会破坏既有冻结测试 `otel_trace_adversarial::at2` 键集白名单与 `observability_reporting_fixes_test::c3_cache_protocol_gating_wire`（`PA51-C3-T6`），因此改为在 `TurnTraceGuard::drop` 与 `langfuse.observation.usage_details` 通道互补落盘。
- **对所有 OTLP 端点无条件开启 HTTP gzip**：会导致本地回环 wire 断言（直接解析未压缩 protobuf 字节流）失败，因此限制仅对非回环远端端点启用。
- **按时间/前缀猜测所有未知模型价格**：违背成本模块「宁缺勿错」原则，故只对模型 ID 明确带 `-free` 后缀且前缀非空的模型返回 `$0.0`，其余未知模型保持 `None`。

## Consequences

- 正面结果：Tempo 与 Langfuse 的 trace / observation 正文、原生 TTFT、Anthropic 缓存分布、`surface:*` 标签、手动重放回执与子树、显式免费模型 `$0` 标价及远端导出压缩均已补齐；Ask 交互挂起不再污染错误率；桌面设置更改即时生效；`check-langfuse.sh` 消除时间窗与 TraceQL 误判。
- 边界与维护约束：所有新增/变更均不改变 `docs/observability.yaml` 的四维适用性结论（tracing / ponySentry issues 维持 `applicable`，metrics / logs 维持结构性 `N-A`）；未在集群或生产外网新增监控端点或未登记 `PONY_*` 变量。
