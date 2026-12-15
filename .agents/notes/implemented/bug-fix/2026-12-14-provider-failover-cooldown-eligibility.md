# Agent Note: 修复 `rate_limited` 冷却短路阻断同步换手与流式入口 `provider_failover_deferred_stream_entry` 结构化事件契约

Status: implemented

## Problem

在跨 provider 换手（`failover`）与冷却注册表（`ProviderCooldownRegistry`）协同运行时，暴露出两类缺陷：

1. **`rate_limited` 冷却短路错误误落 `"other"` 导致同步换手被静默阻断**：
   - `ensure_not_cooling()` 在主 provider 处于限流冷却期时短路返回文案 `provider <name> 处于限流冷却中（rate_limited），预计 <N>s 后恢复；本次未发起请求；retry_after=<N> ...`。
   - `RATE_LIMIT_LONG_BACKOFF_HINTS` 原先仅收录 `"rate_limit"` 而未收录 `"rate_limited"`，且 `hint_matches` 强制词边界匹配，导致上述短路文案无法命中限流词表，`classify_error_class` 误判为 `"other"`、`failover_eligible` 返回 `false`，同步入口 `failover_decide_with_tools` 直接放弃换手而非切向备用 provider。
2. **流式入口推迟换手缺乏封闭结构化观测事件与 `!supports_streaming` 分支覆盖**：
   - 按 ADR `2026-11-09-provider-failover-and-upstream-policy`，流式入口暂不自动换手，需要留下可机读的推迟换手取证事件以便排障与后续演进。
   - 初版实现将 `provider_failover_deferred_stream_entry` 通过 `provider_log` 拼成纯文本行，与既有 `provider_failover_switched` / `provider_failover_skipped_cooldown` / `provider_failover_exhausted`（均经 `log_json_with_fields` 输出封闭 JSON 字段）口径分裂；同时 `continue_with_tool_result_stream_bounded` 与 `continue_with_tool_results_stream_bounded` 的 `!supports_streaming` 同步回退分支遗漏补记，且批量流式分支将内部函数名 `dispatch_followup_stream_bounded` 暴露为 `entry`。

## Decision

1. **增补 `RATE_LIMIT_LONG_BACKOFF_HINTS` 词项 `"rate_limited"`**：
   - 在 `crates/pony-provider/src/retry.rs` 的 `RATE_LIMIT_LONG_BACKOFF_HINTS` 中加入 `"rate_limited"`（与 `"rate_limit"` 并列），使 `ensure_not_cooling()` 产出的 `rate_limited` 冷却短路文案准确命中 `classify_error_class == "rate_limited"`、`failover_eligible == true`、`is_rate_limit_cooldown_error == true`。
   - 保持 `ProviderRetryPolicy::classify` 对冷却短路错误仍判为 `NonRetryable`（不在单跳内重复发起 HTTP 重试，由上层换手链零 HTTP 切向备用 provider）。
2. **统一 `provider_failover_deferred_stream_entry` 为封闭结构化 JSON 事件契约**：
   - 在 `crates/pony-provider/src/provider/mod.rs::maybe_log_deferred_stream_failover` 中改用 `pony_observability::otel::log::log_json_with_fields("warn", "provider_failover_deferred_stream_entry", None, ...)` 输出本地 JSONL 事件，不再使用 `provider_log` 纯文本拼接。
   - **触发门控**：仅在 `!cancelled && !emitted_visible && !chain.is_empty() && failover_eligible(verdict_source)` 全部满足时记录；用户取消、已发出可见 `ProviderStreamChunk::Text`（此时流安全永久禁止换手而非推迟）或非换手类错误（如 400/500）一律不记。
   - **封闭字段清单**（与 `provider_failover_switched` / `provider_failover_skipped_cooldown` / `provider_failover_exhausted` 字段命名对齐）：
     - `level`: `"warn"`（固定）
     - `message`: `"provider_failover_deferred_stream_entry"`（固定事件名）
     - `trace_id`: `Option<String>`（由 `otel::log` 自动补齐当前 trace_id 或 `null`）
     - `entry`: 公开流式入口名（`decide_with_tools_stream_bounded` / `continue_with_tool_result_stream_bounded` / `continue_with_tool_results_stream_bounded`，禁止暴露内部辅助函数名 `dispatch_followup_stream_bounded`）
     - `provider_name`: 当前主 provider 名称（字符串）
     - `model`: 当前主 provider 模型名（字符串）
     - `error_class`: 经 `crate::retry::classify_error_class` 归类的封闭错误类（封闭枚举：`"quota"` / `"rate_limited"` / `"timeout"` / `"auth"` / `"network"` / `"bad_request"` / `"other"`；HTTP 503 归入 `"other"`）
     - `failover_candidates_count`: 已配置的换手候选数量（整数）
     - `failover_candidates`: 已配置的换手候选 `provider_name` 有序列表（字符串数组）
3. **补齐 `!supports_streaming` 分支与四维可观测登记**：
   - 在 `continue_with_tool_result_stream_bounded`（`crates/pony-provider/src/provider/mod.rs`）与 `continue_with_tool_results_stream_bounded`（`crates/pony-provider/src/provider/batch_followup_stream.rs`）的 `!supports_streaming` 同步回退分支错误返回前，按同一门控（`!cancelled && !emitted_visible`）调用 `maybe_log_deferred_stream_failover`。
   - 在 `docs/observability.yaml` 登记 `provider_failover_deferred_stream_entry` 的四维归属（本地 JSONL 取证事件，不新增远端上报或 `/metrics` 出口）。

## Alternatives considered

1. **放宽 `hint_matches` 词边界匹配（改为子串匹配）来让 `"rate_limit"` 匹配 `"rate_limited"`**。否决：词边界匹配是防止误伤数字/标识符子串（如 `1525`/`5250ms`）的安全红线，放宽会破坏既有的封闭分类真值表。
2. **保持 `provider_log` 纯文本 `key=value` 拼接，仅在日志消息中用字符串解析**。否决：与同模块 `provider_failover_switched`/`skipped_cooldown`/`exhausted` 的 `log_json_with_fields` 契约不一致，破坏日志分析器与脱敏流水线的根级字段结构化消费。
3. **在流式入口直接执行跨 provider 换手**。否决：违反 ADR `2026-11-09-provider-failover-and-upstream-policy` 的阶段范围约束，且流式换手涉及跨协议增量缓冲与上下文回放语义，须另立专项设计，本次只补齐推迟留痕。

## Consequences

- 主 provider 处于 `rate_limited` 冷却期时，同步 `decide_with_tools` 在 0 次主 provider HTTP 请求下即可正确换手到备用 provider。
- 所有流式公开入口（含 `!supports_streaming` 回退分支）在满足门控时均产出统一、可反序列化断言的 `provider_failover_deferred_stream_entry` JSONL 事件，并在 `crates/pony-provider/src/provider/tests_failover.rs` 中以真实入口端到端正负例（503/429、单/批量流式与非流式、400、真实 503 后退避期取消、已发可见 Text 后断流）锁定回归。
