# Agent Note: 子代理有界优先级队列背压指标与会话级角色权限预设

Status: implemented

## Context

`B1796122744610`（`[P1-1]`）要求：
1. 在子代理并发超限时默认进入有界优先级队列等待并暴露背压指标（而非直接 `subagent_busy` 拒单）；
2. 支持按会话声明工具白名单/黑名单、角色权限预设（如禁止后台 Worker 直接触发人工交互工具 `ask_user` / `Ask`）与独立预算隔离。

## Decision

1. **有界优先级队列背压指标与生产默认排队（`crates/pony-agent-core/src/agent/priority_queue.rs` + `subagent_runtime.rs` + `control_plane/` + `pony-tui/bootstrap.rs`）**：
   - 新增 `SubagentQueueMetrics`（`inflight`、`maxConcurrent`、`queueDepth`、`maxQueueDepth`、`totalAdmitted`、`totalEnqueued`、`totalRejectedFull`、`totalTimedOut`、`totalCancelled`）与 `SubagentPermitQueue::metrics()` / `SubagentRuntimeScope::queue_metrics()` / `HostControlPlane::subagent_queue_metrics()`；
   - 新增 `SubagentQueueConfig::production_default()`（深度 32、排队等待 30s）与 `HostControlPlaneBuilder::with_default_subagent_queue()`，并在 TUI 生产控制面默认启用（`SubagentQueueConfig::default()` 保留 `Duration::ZERO` 兼容既有瞬时 `subagent_busy` 契约测试）。
2. **会话级角色权限预设与工具白/黑名单（`crates/pony-tools/src/governed_executor.rs` + `runtime/builder.rs` + `control_plane/`）**：
   - 新增 `SessionRolePreset`（`Interactive`、`BackgroundWorker`、`ReadOnlyAuditor`）、`SessionToolPolicy`（支持规范名/模型可见名/descriptor_id 归一化匹配，`denied_tools` 优先级高于 `allowed_tools`，并携带 `max_tool_followups` / `max_tokens` 预算上限）与按控制面实例隔离的 `SessionPolicyRegistry`；
   - `GovernedPolicyEvaluator::decide_with_context` 在 `is_ask` 判定**之前**先执行 `SessionPolicyRegistry` 拦截，确保 `BackgroundWorker` / `ReadOnlyAuditor` 调用 `ask_user` / `Ask` 时直接返回 `PermissionVerdict::Deny`（`session_tool_policy_deny`），绝不误入 `WaitingHost` 阻塞等待人工输入；
   - `HostControlPlane` 暴露 `set_session_role_preset`、`set_session_tool_policy`、`get_session_tool_policy` 并与 `AgentRuntimeBuilder::session_policies` 共享同一 `Arc<SessionPolicyRegistry>`；
   - `SubagentRunRequest` 新增可选 `role_preset` 字段，自动合并预设工具黑/白名单与默认步数/Token 预算上限。

## Consequences

- **正向**：控制面可实时观测子代理队列背压与拒单/超时/取消计数；后台 Worker 与只读审计会话可在工具策略层与子代理派发层双重强制拦截人工交互与写/执行工具，同时拥有独立步数/Token 预算隔离。
- **边界**：`SessionPolicyRegistry` 严格按控制面实例隔离（非全局单例），多控制面并发互不污染；`HostControlPlaneBuilder::runtime_builder(...)` 延迟至 `build()` 时统一注入 `session_policies`，确保 TUI/桌面生产入口与默认构造共享同一策略注册表；`SessionToolPolicy` 中的工具白/黑名单对全部 `GovernedPolicyEvaluator` 生效，而 `max_tool_followups` / `max_tokens` 预算上限目前作用于子代理 `SubagentRunRequest.role_preset` 路径。

## Alternatives considered

1. **将 `SubagentQueueConfig::default()` 直接改为 30s 等待**：会导致大量依赖瞬时 `subagent_busy` 的既有单元测试每次额外等待 30s 超时。保留 `default()` 为 `Duration::ZERO` 并提供显式 `production_default()` / `with_default_subagent_queue()` 兼顾生产背压与测试速度。
2. **仅在 `ToolSurfacePolicy` 层过滤工具而不接入 `GovernedPolicyEvaluator`**：仅靠模型可见工具表过滤无法防住模型幻觉调用或直接 dispatch 路径触发 `Ask -> WaitingHost`。在 `GovernedPolicyEvaluator::decide_with_context` 最前端拦截彻底消除绕过风险。

## Reintroduction conditions

若未来引入外部策略引擎（如 OPA/WASM 规则插件）统一接管所有会话级工具权限裁决，可将 `SessionPolicyRegistry` 抽象为该引擎的默认本地后端实现，保留 `HostControlPlane::set_session_role_preset` / `set_session_tool_policy` 与 `subagent_queue_metrics` 对外契约不变。

## Verification

- `cargo test -p pony-tools --lib session_role_preset`（1/1 PASS）
- `cargo test -p pony-agent-core --lib priority_queue`（4/4 PASS）
- `cargo test -p pony-agent-core --lib subagent_runtime`（10/10 PASS）
- `cargo test -p pony-agent-core --test p0_infra_foundation`（8/8 PASS，含 `p1_1_bounded_queue_metrics_and_session_role_preset_enforcement`）
- `cargo check -p pony-tui --all-targets`、`size:check`、`adr:check`、`rust:lint`、`backlog lint/doctor/verify-archive` 全绿。
