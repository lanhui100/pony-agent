# Agent Note: 通用 Rust Agent SDK 四项演进（实例隔离、SSE 实时流、分布式检查点与跨阶段 AgentNode）

Status: implemented

- **关联记录**：
  - `.agents/notes/implemented/architecture/2026-12-28-minimal-pony-workflow-engine.md`（`pony-workflow` 基础架构）
  - `.agents/notes/implemented/architecture/2026-12-28-mountable-pony-http-router.md`（`pony-http` 可挂载路由器架构）
  - `.agents/notes/implemented/architecture/2026-12-05-protocol-remove-oncelock-service-locators-and-di.md`（L0 服务定位器清理）
  - `.agents/notes/implemented/architecture/2026-11-29-crate-layering-enforcement-and-host-io-convergence.md`（L0–L5 分层门禁）

## Problem

PR `#367` 已建立 `pony-workflow`、`pony-http` 与 `orchestration_registry`，但要将 `pony-agent` 作为领域无关、可嵌入多副本生产后端的通用 Rust Agent SDK（替代 LangGraph + LangChain），仍存在四处通用缺口：

1. **进程级全局单例残留引发并发串扰**：`pony-agent-core` 中 `turn_flow_registry`、`session_prefix_freeze`、`skill_invocation`、`title_commands`、`orchestration/settlement` 与 `runtime/limits` 仍持有进程级 `OnceLock<Mutex<...>>` / 全局覆写，多实例并发运行时会共享事件通道、监听器、去重集合与限额配置。
2. **缺少实时 SSE 流式订阅与断线补推**：`pony-http` 仅有短请求 REST 端点，`pony-workflow` 缺少运行期实时事件广播通道，客户端无法通过 SSE 实时接收节点进展、挂起与终态事件，也无法基于 `Last-Event-ID` 断线无漏重放。
3. **缺少分布式 PostgreSQL 检查点后端与跨实例取消原语**：`pony-workflow` 目前仅有内存与本地 `SessionLogCheckpointStore`，多副本部署下无法共享持久化快照、保证数据库级原子防重放 `consume_resume_token` 以及跨实例取消在途工作流。
4. **`AgentNode` 跨阶段配置与通用端到端示例不足**：`AgentNode` 目前硬编码空 `history` 与空 `provider_id`/`model_id`，不支持跨阶段共享对话上下文、流式 `NodeDelta` 事件透传与协作取消桥接，也缺少一份领域无关的完整嵌入式 SDK 示例。

## Decision

在严格遵守「100% 领域无关」「对本地单体（TUI / Desktop / CLI）零破坏、零默认开销」「复用极简原语、不引入重型 DSL」三条红线的前提下，分四阶段增量完成并全部通过两路对抗审核：

1. **阶段一（残余全局态实例隔离）**：
   - 新增 `RuntimeIsolationScope`（`crates/pony-agent-core/src/agent/runtime_isolation.rs`），将 `TurnFlowRegistry`、`TeamRegistry`（含结算信号监听器、活动版本与子代理事件观察器）、`SessionPrefixFreezeRegistry`、`SkillInvocationMissRegistry`、`AutoTitleAttemptRegistry` 与 `RuntimeLimitsOverride` 全部收口为支持线程作用域绑定与 panic-safe 恢复的实例级注册表。
   - 接入 `AgentRuntimeBuilder::isolation_scope(...)`（与 `team_registry(...)` 双向指针一致）、`start_turn_stream_with_control_and_facts`、`run_turn_with_facts`、`HostControlPlane::maybe_generate_session_title` 及跨线程 `std::thread::spawn` 传播；保留全部既有自由函数回落默认全局槽位以保证单体零破坏。
2. **阶段二（Workflow / HTTP 实时 SSE 流式推送）**：
   - 在 `pony-workflow` 新增 `WorkflowEventBus`、`WorkflowEventKind::NodeDelta`、`WorkflowRunStatus::is_terminal()`、`WorkflowEvent::is_terminal()`、`WorkflowEngine::{with_event_bus, event_bus, subscribe, list_events, emit_event}` 与 `publish_resume_events`。
   - 在 `pony-http` 新增 `GET /v1/workflows/runs/{run_id}/events` SSE 端点：强制 `AuthenticatedPrincipal` 与 `verify_run_tenant_ownership`，采用「终态零通道回放 / 非终态先订阅再回放、按 `seq` 去重 + `Lagged` 追平 + `tx.closed()` 立即清理与 RAII `BusPruneGuard`」机制，支持 `Last-Event-ID` 请求头与 `lastEventId` 查询参数。
3. **阶段三（分布式 `PostgresWorkflowCheckpointStore` 与跨实例取消）**：
   - 在 `pony-storage` 的 `PostgresQueryExecutor` 新增**强制实现**的对象安全单事务入口 `run_in_transaction`（移除基于普通 `execute("BEGIN"/"COMMIT")` 的不安全默认实现，确保生产连接池驱动绑定独占连接/事务对象）。
   - 在 `pony-workflow` 可选 feature `remote-storage` 下实现 `PostgresWorkflowCheckpointStore`（参数化 SQL + `table_prefix <= 42` 白名单校验 + 事务内 `SELECT pg_advisory_xact_lock(hashtext($1))` 按 `run_id` 串行化序号分配 + `save_snapshot` 先执行 `UPSERT` 并校验受影响行数后写事件、零受影响行回滚防孤儿事件 + `NULLIF($4, '')` + `WHERE EXCLUDED.seq > table.seq`）及 `InMemoryWorkflowPostgresExecutor`（含真快照暂存回滚与 SQL 契约审计日志）。
   - 新增 `CancellationCoordinator`（支持进程内 `tokio::sync::Notify` 免轮询即时唤醒与远端轮询）、`InMemoryCancellationCoordinator` 与 `RedisCancellationCoordinator`（512 字节 UTF-8 安全原因截断与 `ttl_seconds.max(1)`），在 `WorkflowCheckpointStore` 新增原子 `cancel_if_suspended`，并在 `WorkflowEngine` 中确保 `resume()` 恢复前先检查取消信号、统一终态 `step_index` 与 `NodeFailed` 事件发射；在 `pony-http` 新增 `POST /v1/workflows/runs/{run_id}/cancel`（覆盖 401/403/404/409、空 body 200 与幂等重复取消）。
4. **阶段四（`AgentNode` 跨阶段增强与通用 SDK 示例）**：
   - 在 `pony-workflow` `agent-node` feature 下保持 `AgentNodeConfig` 与 `build_headless_runtime` 签名 100% 兼容，新增 `build_headless_runtime_builder`（默认独立 `RuntimeIsolationScope`）以及 `AgentNode::{from_factory, with_provider_model, with_shared_history, with_stream_bridge}`（跨阶段有界共享对话历史、流式与非流式统一走 `start_turn_stream_with_control` + `CancellationToken` + `CancelBridgeGuard` 协作取消、`turn:suspended` 映射为 `NodeOutcome::Suspended`、以及无锁每执行工厂构造）。
   - 新增领域无关参考示例 `crates/pony-http/examples/generic_sdk_host.rs` 演示完整启动、挂起恢复、`Last-Event-ID` SSE 回放与取消链路。

## Alternatives considered

- **直接在 `pony-storage` / `pony-workflow` 引入 `sqlx` 或 `tokio-postgres` 作为硬依赖**：落选。引入重量级数据库驱动会破坏工作区 `--locked` 约束、增加默认编译体积与 OpenSSL/TLS 跨平台风险；复用 `pony-storage` 既有的 `PostgresQueryExecutor` 与 `RedisCommandExecutor` 接缝，宿主可自由注入生产连接池，SDK 层零重依赖膨胀。
- **在 `AgentRuntime` 所有内部函数签名中透传 6 个新参数取代 `thread_local!` 作用域守卫**：落选。会引发 `pony-agent-core` 数十个内部文件大面积签名抖动并触碰文件大小门禁；采用 `Arc<RuntimeIsolationScope>` + panic-safe `thread_local!` 守卫 + 跨线程显式传播 + 默认全局回落模式，改动最小且与既有 `orchestration_registry.rs` 风格统一。
- **在 `pony-http` 中用 WebSocket 替代 SSE 推送工作流事件**：落选。工作流运行事件订阅是典型的服务端单向推流，SSE 原生支持 HTTP/1.1 & HTTP/2、反代穿透友好、自带 `Last-Event-ID` 断线重连语义且零新增依赖。

## Consequences

- **单机零回归与零默认膨胀**：默认 `pony-workflow` 不启用 `remote-storage` 与 `agent-node`，完全不引入 `pony-agent-core` 或外部数据库驱动，保持 `--offline --locked` 与 `check-crate-layering.mjs`（13 个 workspace 成员 0 违规）全绿。
- **端到端验证闭环**：四阶段均通过对应单元/集成测试与 2 路独立对抗审核（`runtime_isolation_test`、`workflow_engine_integration`、`remote_storage_distributed` 含中事务故障回滚与并发取消/恢复竞态、`agent_node_integration`、`router_integration`、`sse_streaming` 及 `generic_sdk_host` 示例）。
- **明确边界与下一阶段集成范围**：
  - 本次演进交付**参数化 SQL 契约与可插拔事务型 Store / Coordinator 抽象层**（`PostgresQueryExecutor::run_in_transaction`、`PostgresWorkflowCheckpointStore` 与 `RedisCancellationCoordinator`），严格保持核心工作区零第三方网络驱动依赖与 `--offline --locked` 构建；
  - 具体的异步 PostgreSQL 连接池驱动适配器（如 `sqlx`/`tokio-postgres`）与 Redis `rediss://` TLS 传输适配留作下一阶段可选 opt-in 集成模块，并在真实 PostgreSQL / Redis 集群环境中补充长连接、TTL 与网络抖动压测。
