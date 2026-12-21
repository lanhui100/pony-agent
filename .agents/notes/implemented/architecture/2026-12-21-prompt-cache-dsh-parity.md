# Prompt Cache DeepSeek Harness Parity (5-Item Optimization)

- **Date**: 2026-12-21
- **Status**: Implemented
- **Branch**: `perf/prompt-cache-dsh-parity`

## Context

Live Langfuse telemetry across 5 production `ponyllm` sessions (`service.version=0.1.184`; 172.58M prompt tokens, 165.46M cached, 7.12M uncached, 95.87% hit rate vs. 99.01% theoretical ceiling) identified 5 structural prompt-cache miss sources compared against `deepseek-harness`:

1. **Replica drift / baseline reset (28.5% of uncached tokens)**: `prompt_cache_key` was only serialized in the JSON body for OpenAI-compatible gateways, omitting HTTP sticky-session headers (`x-session-id`, `x-prompt-cache-key`, `x-deepseek-harness-session-id`) used by upstream L7 proxies/routers.
2. **Compaction prefix-fork breakage & conservative headroom (20.0%)**: Compaction triggered early with `headroom_tokens = 32_768` and pruned tool outputs before Prefix-Fork summarization, breaking cache prefix reuse on the summarization call itself.
3. **400-message sliding window (`TRANSCRIPT_CONTEXT_MESSAGE_LIMIT = 400`) (4.8%)**: Evicting the oldest message every turn after 400 messages caused continuous mid-history prefix invalidation.
4. **Model failover ping-pong (5.1%)**: When primary cooldown expired (~60s), requests immediately bounced back from the warm backup model to primary, discarding the backup's KV cache.
5. **All-or-nothing `<system-reminder>` deduplication**: Changing any single runtime field (`Focus file`, `Todos`, `Active goal`) re-emitted the entire ~120-token `Environment:` block and all unchanged sections.

## Decision

1. **HTTP Sticky-Session Headers (`pony-provider`)**: Propagate validated `x-session-id`, `x-prompt-cache-key`, and `x-deepseek-harness-session-id` HTTP headers on compatible/known gateways and local proxies (while keeping strict third-party gateways clean) across OpenAI Completions, OpenAI Responses, and Anthropic Messages endpoints, decoupled from JSON body serialization.
2. **Compaction Headroom & Verbatim Prefix-Fork (`pony-provider`, `pony-agent-core`)**: Align default headroom to `65_536` with a smooth monotonic small-window guard (`min(headroom, message_budget / 2)`), preserve verbatim Prefix-Fork using provider-matched `measured_input_tokens` + post-measurement growth guard, and retry with pruned messages under a shared 60s deadline budget on context-overflow errors.
3. **Append-Only Native Transcript (`pony-agent-core`)**: Remove the hardcoded 400-message sliding window (`TRANSCRIPT_CONTEXT_MESSAGE_LIMIT` / `recent_transcript_slice`), relying on token-pressure compaction and `truncate_native_messages` as the sole upper-bound safety net.
4. **Session-Level Failover Stickiness (`pony-provider`)**: Pin a session's `prompt_cache_key` to its healthy failover target in `ProviderCooldownRegistry` with sliding TTL and capacity bounds across `decide_with_tools`, `decide_with_tools_stream_bounded`, `continue_with_tool_result`, `continue_with_tool_results`, and `dispatch_followup_stream_bounded`, while preserving pins on user cancellation and evicting on backup failure, cooldown, or chain reconfiguration.
5. **Structured `<system-reminder>` Diff Deduplication (`pony-agent-core`)**: Replace exact-string deduplication with pure chronological replay over retained `native_transcript` in `volatile_reminder_diff.rs`, emitting only changed stateful sections, explicit one-time cleared markers (`*: none.` / `Plan mode is inactive.`), and per-turn ephemeral notices, with case-insensitive `</system-reminder>` escaping.

## Alternatives considered

- **Send sticky-session HTTP headers unconditionally to all third-party endpoints**: Rejected because strict third-party OpenAI/Anthropic-compatible proxies may reject unknown `x-*` headers with 400/CORS errors; gating via `AffinityIdentity` keeps third-party gateways clean while covering PonyLLM/DeepSeek/local proxies.
- **Raise the message sliding window from 400 to 1000 instead of removing it**: Rejected because any fixed message-count sliding window still causes per-turn prefix eviction once reached; token-budget compaction + `truncate_native_messages` already bound context size cleanly.
- **Maintain an in-memory map for `<system-reminder>` diff state instead of replaying `native_transcript`**: Rejected because external mutable state can drift after compaction, truncation, session resume, or subagent fork; pure replay over the retained `native_transcript` is stateless and self-healing.
