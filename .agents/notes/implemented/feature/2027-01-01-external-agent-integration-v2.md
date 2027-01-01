# Agent Note: External AI Agent Integration v2（Phase 1A & 1B）

Status: implemented

## Problem

既有 `pony-acp` / `acp_delegate` 仅内置 `opencode` 与 `agy` 两条预设 agent，缺少本地可用性探测（CLI `--doctor` 与桌面端设置页无法预检已安装外部 agent）、缺少限流（429 / `-32029`）与配额耗尽的稳定错误码区分，且外部 ACP agent 只能通过单独的 `acp_delegate` 一次性调用，无法复用 `subagent` / `spawn_teammate` 的工作树隔离、多轮会话恢复（`session/load`）与团队编排通道。

## Decision

1. **内置 7 条外部 ACP agent 清单与跨端探测面（Phase 1A）**：
   - 在 `crates/pony-acp/src/config.rs` 将内置默认清单扩充至 7 条（`opencode`、`agy`、`claude-acp`、`codex-acp`、`gemini-cli`、`goose`、`kiro-cli`），保持与 `providers.json` 独立，用户自定义 `~/.config/pony-agent/acp-agents.json` 优先级不变。
   - 新增 `crates/pony-acp/src/probe.rs`（`probe_agent` / `probe_all_agents`），每个 agent 探测固定预算 1500ms；复用 `apply_child_env` 敏感环境白名单与 `ProcessTree` / `process_group(0)` / `reap_child_and_tree` 进程树收口，并通过独立线程 + deadline 通道消费 stdout/stderr，防止后台孙进程占住管道写端阻塞调用线程。
   - 新增 CLI 旗标 `pony acp --doctor`（`crates/pony-cli/src/acp_cli.rs`）与 Tauri 命令 `acp_probe_agents`（`src-tauri/src/commands/acp.rs` + `src-tauri/src/lib.rs` 注册），提供只读本地探测能力。

2. **结构化错误分类扩张（Phase 1A）**：
   - 在 `crates/pony-acp/src/transport.rs` 的 `classify_jsonrpc_error` 中新增稳定错误码 `acp_rate_limited`（`RateLimited { message, retry_after_ms }`）与 `acp_quota_exceeded`（`QuotaExceeded { message, retry_after_ms }`），经 `crates/pony-acp/src/session.rs` 的 `build_failure_result_with_retry` 透传 `retryAfterMs` 至 `ToolResult.error`。
   - 分类次序严格以限流（`code == 429 || code == -32029` 或限流关键词）优先于配额关键词（`quota` / `insufficient_quota` / `billing` / `credit` / `usage limit` / `额度`），防止真实 429 文案（如 `Rate limit reached`）被误判为配额耗尽。

3. **统一编排通道接入 `external_agent` 与 `acp_delegate` 增强（Phase 1B）**：
   - `acp_delegate` 新增可选参数 `use_worktree`、`resume_session_id`、`additional_directories`，恢复会话时走 `AcpAgentSession::connect_with_full_options` → `session/load`（不先发孤儿 `session/new`），仅在成功/受控结算后调用 `GitWorktreeLease::keep()`。
   - `subagent` 与 `spawn_teammate` 新增 `external_agent` 参数，在 `crates/pony-agent-core/src/agent/orchestration/external_agent.rs` 统一校验互斥约束（禁止与 `provider_id` / `model_id` / `model` / `tier` / `fork_from` / `fork_context` / `resume_subagent_id` / `context="fork"` 混用），支持多轮队友 `session/load` 恢复（`-32601` 降级新会话并附前轮摘要）与 `interrupt_agent` 取消传播。

## Alternatives considered

- **探测子进程仅用 `child.kill()` 并在 `try_wait()` 后直接 `read_to_end`**：实现简单，但在 `npx` / `.cmd` / wrapper 脚本场景下孙进程会逃逸并继承管道写端，导致 `read_to_end` 永久阻塞 Tauri 阻塞线程池；因此改用 `ProcessTree` + `process_group(0)` + 独立读线程 deadline 收口。
- **在 `classify_jsonrpc_error` 中先判配额关键词（含 `limit reached`）再判限流**：会将 OpenAI/Anthropic 风格的 `429 Rate limit reached` 错归为 `acp_quota_exceeded`，误导调用方停止退避重试；因此将 429/`-32029`/限流判定前置并收敛配额强信号词表。
- **为外部 agent 单独新增 `spawn_external_teammate` / `external_subagent` 工具**：会膨胀模型可见工具面并割裂编排心智；复用既有 `subagent` / `spawn_teammate` 并以单一互斥漏斗校验 `external_agent` 可保持 48 项内建工具总数不变，仅扩展既有 schema。
- **恢复会话时先 `spawn`（发 `session/new`）再 `session/load`**：会在外部 agent 侧残留孤儿会话；因此新增 `connect_with_full_options` 仅完成握手与能力协商，再按需调用 `load_session` 或 `open_new_session`。

## Consequences

- **收益**：CLI 与桌面端可安全预检 7 类外部 ACP agent；429 限流与配额耗尽语义清晰；`acp_delegate`、`subagent`、`spawn_teammate` 共享统一外部 agent 调度、worktree 隔离与会话恢复通路。
- **契约与门禁**：`acp_delegate` / `subagent` / `spawn_teammate` 工具 schema 扩展已同步刷新黄金哈希与 `docs/observability.yaml` 四维归属声明；新增 `acp_v2_phase1a_contract`、`acp_v2_phase1b_contract` 与 `probe::tests::probe_agent_reaps_grandchild_holding_pipe_within_budget` 验收门禁。
