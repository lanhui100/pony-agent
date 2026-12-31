# Agent Note: 不向上游声明输出上限，并把 SSE 截断/提前断流显式判为错误

Status: implemented

- 日期：2026-12-31
- 交付面：`crates/pony-provider`（`config/gateway_defaults.rs`、`provider/wire_format.rs`、
  `provider/responses_api.rs`、`provider/openai_sse.rs`、`retry.rs`）、
  `crates/pony-agent-core/src/agent/runtime/compaction_ops.rs`
- 关联：`.agents/notes/implemented/feature/2026-12-14-pr-review-adopt-json-quiet-no-persist.md`

## Problem

PR 无头审核连续 4 次以「审核 JSON 尾字符非 `}`」Fail-Closed，单次耗时 10–23 分钟，远低于
`--timeout 30m`；同批另有一次完整输出直接 PASS。根因有两条：

1. **网关兜底把输出上限锁死在 4096**：CI 走 `-g`（`PONY_REVIEW_USE_GATEWAY=1`），CLI 因此跳过
   注册表并回落 `gateway_fallback_selection`，其中 `max_output_tokens: 4096` 被原样下发为
   `max_tokens: 4096`。深度思考模型的推理 token 也计入该上限，整轮（含 JSON 结论）在 1–3k
   字符处被上游截断（`finish_reason=length`）。本地 `providers.json` 里 deepseek-free 配的是
   128000，但 CI 无该文件且 `-g` 强制兜底，故用不上。
2. **流式解析对截断视而不见**：`OpenAiSseAccumulator` 只读 `choices[0].delta`，不读
   `finish_reason`；EOF 未收到 `[DONE]` 也直接按已累计文本成功返回。于是半截 `final_text`
   被包成 `status=completed` 交给上游调用方，直到 `scripts/pr-review.mjs` 解析 JSON 时才报
   形状错误，CI 日志里没有任何 `finish_reason` 或 token 用量线索。Responses 流同样缺
   「未收到 `response.completed` 终态事件」检测。

## Decision

1. **`max_output_tokens == 0` 作为「不向上游声明输出上限」的哨兵**：
   - `gateway_fallback_selection` 改为 `max_output_tokens: 0`；
   - OpenAI Chat Completions 请求体在哨兵 0 时从 JSON 体移除 `max_tokens`
     （`with_openai_request_options` 统一收口）；
   - Responses 请求体在哨兵 0 时不下发 `max_output_tokens`；
   - Anthropic Messages 协议强制要求 `max_tokens` 字段，不可省略；哨兵 0 时取
     `ANTHROPIC_REQUIRED_MAX_TOKENS_FALLBACK = 128000` 作为协议兜底；
   - 压缩请求上限计算把 0 哨兵视为「未声明上限」，取 `COMPACTION_MAX_OUTPUT_TOKENS`
     （保留本地压缩摘要的输入预算预留语义，不再退化成 1）。
2. **OpenAI SSE 累积器记录终态**：解析并保存 `choices[0].finish_reason` 与 `[DONE]` 哨兵；
   `finish_reason=length` → 返回「provider 输出被截断」错误；`content_filter` → 返回「被内容
   过滤器截断」；EOF 时既无 `[DONE]` 也无 `finish_reason` → 返回「provider 流式返回提前结束」
   错误；`finish_reason=stop` 等价正常终态（不要求 `[DONE]`）。流结束时打印
   `provider:sse-finish finish_reason=<v> saw_done=<bool> prompt_tokens=… completion_tokens=…`
   诊断行。
3. **Responses 流补终态哨兵**：未收到 `response.completed` / `response.response.completed`
   就结束 → 返回「responses 流式返回提前结束」错误（`response.failed|incomplete|error` 既有
   显式报错不变）。
4. **截断/提前断流归入传输层可重试分类**：`UPSTREAM_TRANSPORT_HINTS` 加入截断与提前结束
   文案，使其走既有 `UpstreamNetwork` 分类；可见文本已输出时仍按既有流安全规则 Abort，
   无可见文本时可重试/换手。无头 CLI 的 `classify_failure` 会把含 `provider`/`sse` 的错误
   落为 exit 4（`ProviderNetwork`），`pr-review.mjs` 既有 exit=4 退避重试即可覆盖。

## Alternatives considered

- **只把 4096 调大到 64k**：仍由本仓替所有模型猜上限，遇到推理 token 更长的模型或上游
  接受不同规则时还会再截断；且 Anthropic 等协议本来就有自己的输出上限语义。故改为「默认
  不设，由上游决定」。
- **给 CLI 加 `--max-output-tokens` 并让审阅 workflow 显式传大值**：把同一份猜测从代码搬到
  workflow，每个新模型/新通道都要重新猜；且不能解决截断被静默当成功的根因。
- **仅在 pr-review.mjs 层对 JSON 解析失败重试**：不修上游链路，每次依然烧 10–20 分钟才能
  发现截断；且 `finish_reason` 仍无日志，线上无法区分上游上限、断流与模型停写。
- **把 0 也发成 `"max_tokens": 0`**：OpenAI 兼容网关普遍把 0 视为非法值（400），必须省略
  字段而不是传 0。
- **Anthropic 也省略 `max_tokens`**：该协议 Schema 要求必填，省略会直接 400，只能保留兜底值。

## Consequences

- 网关兜底与 OpenAI/Responses 请求体不再下发本地猜测的输出上限；上游按自身模型上限决定，
  截断风险不由本仓 4096 制造。
- 任何来源的截断/提前断流会以明确错误暴露并进入既有重试路径，不再伪装成正常完成；CI 日志
  多出 `provider:sse-finish` 行，可直接区分 `finish_reason=length`、缺 `[DONE]` 与正常收尾。
- 依赖旧「EOF 无终态也算成功」宽容行为的流式 mock 需要补 `[DONE]`/终态事件（既有单测已同步）。
- Anthropic 协议下 0 哨兵仍会下发 128000 兜底（协议强制），属于已知且带注释的例外。
