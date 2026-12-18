# Agent Note: Prompt Cache 全链路前缀稳定化与子智能体三模式架构

Status: implemented

## Problem

基于 Langfuse 线上长会话诊断（`pa_01a286cb-baae-7d40-8b38-bdd6d9ade315`，release `0.1.184`）与既有 `deepseek-harness` 对比审计，Pony Agent 的主智能体 prompt-cache 命中率为 `96.57%`（80 次调用中跨轮断裂贡献 `147,218` miss），子智能体命中率为 `94.65%`（4 路只读审计子智能体冷启动 + 副本漂移贡献 `621,714` miss）。根因分布在四层：

1. 运行时尾注 `<system-reminder>` 未按原生事件持久化，导致跨轮回放与首轮请求在 `User_1` 后即分叉，且 follow-up 与 transcript 采用两套不同的工具裁剪预算，触发历史原地改写；
2. `semistable` 前缀嵌入 `session={conversation_id}` 阻断同工作区跨会话缓存共享，OpenAI 兼容链路缺 `prompt_cache_key`，Anthropic 消息尾部缺动态 `cache_control` 断点；
3. 子智能体工具契约混用单一启动语义，缺少领域无关的三模式指引，且 `fork_context` 仅做摘要注入而非真实 KV-cache 前缀继承，跨父会话/运行态隔离与 Anthropic tool-use 闭环修复不足；
4. 会话中途 `delegation_pool` 与 `memory` 变更直接改写头部前缀，以及降级路径下外部工具未按名称确定性排序，导致中途缓存失效。

## Decision

分四阶段落地端到端前缀稳定化与子智能体三模式机制：

1. **Phase 1（持久化运行时尾注与统一裁剪预算）**：
   - 新增 `TurnEvent::RuntimeReminder`，仅投影到 `NativeTranscriptProjectionState` 而不污染用户可见 `HistoryProjectionState`，并在 `HistorySquash` 时剥离孤立前置 reminder；
   - 统一 `is_runtime_injected_user_tail_text` 与 `is_real_native_user_message` 判定，对 `native_volatile_context_messages` 去重，并在完成/失败/取消/挂起/溢出挽救等全部终态持久化 `post_user_native_tail`；
   - 统一 `PruneBudget::PROVIDER_FOLLOWUP == PruneBudget::TRANSCRIPT`（`12_000 / 4_500 / 2_500`），并为 Anthropic 实现确定性 `coalesce_adjacent_user_messages`。
2. **Phase 2（跨会话前缀共享、路由键与 Anthropic 尾部断点）**：
   - 从 `semistable` 中移除 `/ session={conversation_id}`，使同工作区不同会话共享 `User_1` 之前的前缀并转绿 `red_wave3_cross_session_same_workspace_shares_prefix_up_to_user1`；
   - 新增 `prompt_cache_key: Option<String>` 与 `derive_prompt_cache_key`，按 host 白名单（`supports_openai_completions_prompt_cache_key`）覆盖 OpenAI Completions 与 Responses API 全路径；
   - 在 `with_anthropic_request_options` 中新增 `attach_anthropic_messages_cache_breakpoint`，剥离陈旧断点、跳过 thinking/空块，保证总断点数不超过 3 个。
3. **Phase 3（领域无关子智能体三模式与真 KV-cache 前缀 Fork）**：
   - 在 `crates/pony-protocol/src/tool_contract/schema.rs` 更新 `TOOL_SUBAGENT` 为严格领域无关的第一性原理三模式说明（`Fresh` / `fork_from` / `resume_subagent_id`，向后兼容 `fork_context`），并同步更新 `tool_surface_singularity` 黄金哈希；
   - 新增 `crates/pony-agent-core/src/agent/subagent_fork.rs`，实现模式解析、目标归属权与运行态冲突校验、`subagent-` 前缀约束、稀疏会话水合与工作区隔离校验、fail-closed 前缀清洗及 Anthropic tool-use 闭环修复；
   - 升级 `SessionStore::seed_forked_session_prefix` 为完整事件日志提交（`HistoryNode` + `ReplaceHistory` / `AppendProviderTranscript` / `UpdateHistoryNode` / `UpdateCursor`），修复 `register_subagent_run` 恢复时原地更新记录避免重复僵尸行。
4. **Phase 4（会话内前缀冻结与降级工具确定性排序）**：
   - 新增 `crates/pony-agent-core/src/agent/session_prefix_freeze.rs`，提供有界（256 槽位）`FrozenPrefixRegistry`，在同一 `last_compacted_trace_turn_id` 纪元且 `turn_count >= last_seen_turn_count` 时冻结 `delegation_pool` 与 `memory` 前缀（仅在首轮、压缩或回退时刷新），并将结构化 `LongTermMemoryEntry` 增删差量下沉至尾部易变 `[Session Memory Delta]`；
   - 在 `crates/pony-provider/src/provider/wire_format.rs` 中对 `legacy_fallback_contract_views` 去重后按 `name` 排序，确保 OpenAI Completions、Responses API 与 Anthropic Messages 三协议下的工具排列无关性。

## Alternatives considered

- **在用户可见历史 `HistoryProjectionState` 中直接保存 `<system-reminder>`**：会污染桌面端/TUI 对话渲染与导出文本，因此单独引入 `TurnEvent::RuntimeReminder` 并仅投影到原生模型轨迹。
- **保留两套工具裁剪预算并在构建请求时动态重算**：会导致同一工具结果在轮内 follow-up 与跨轮 transcript 回放时产生不同截断字节，必然触发前缀失配；统一为单一 `PruneBudget` 更简洁且具单调稳定性。
- **对所有 OpenAI 兼容网关无条件发送 `prompt_cache_key`**：部分第三方兼容网关会对未知顶层字段返回 400 错误，因此采用 host 判定门控而非全局无条件附加。
- **仅靠文本摘要实现子智能体上下文继承，或在 schema 中写入编程场景示例**：文本摘要无法命中主会话 KV-cache 前缀，且领域示例会窄化通用智能体行为；改为真实前缀种子 + 领域无关三模式契约。
- **每次记忆更新都直接刷新头部 `memory` 区块**：会在长会话中打断已有 KV-cache 前缀，改为纪元内冻结头部 + 尾部增量 delta 注入，兼顾缓存命中率与记忆可见性。

## Verification

- `npm run adr:check`、`npm run size:check`、`npm run placeholder:check`、`npm run root:allowlist:check`、`npm run lock-scope:check`、`npm run layering:check`、`npm run backlog:gate`、`npm run secrets:check:all`；
- `cargo test` 覆盖 `pony-protocol`、`pony-provider`、`pony-storage`、`pony-agent-core`（含 `context_cache_red_contract`、`subagent_fork`、`subagent_boundary_controls_test`、`tool_surface_singularity`、`tests_tool_surface`、`session_prefix_freeze`）；
- `npm run rust:lint` 与非 Tauri release 编译校验。
