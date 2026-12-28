# Agent Note: 极简通用工作流引擎 pony-workflow 架构（Node + Route + 宏级 Hook + SessionLog 持久化）

Status: implemented

- **关联提交**：`e510ba9e`（PR `#367`）
- **相关记录**：
  - `.agents/notes/implemented/architecture/2026-11-08-session-log-file-truth-source.md`（`SessionLogStore` 单源事件日志）
  - `.agents/notes/implemented/architecture/2026-11-29-crate-layering-enforcement-and-host-io-convergence.md`（工作区 L0–L5 分层契约）
  - `.agents/notes/implemented/architecture/2026-12-28-mountable-pony-http-router.md`（HTTP 挂载层对 `pony-workflow` 的暴露与租户隔离）
  - `.agents/notes/archived/architecture/2026-11-01-extensibility-three-layer-model.md`（历史记录：早期 `workflow()` 仅为桩）

## Problem

在引入 `pony-workflow` 之前，编排能力强耦合在 `pony-agent-core` 的会话/队友循环中，存在三类结构性缺口：

1. **缺少独立、可复用的宏级工作流抽象**：业务编排（多步骤流水线、条件分支、人工审批挂起与恢复、子图嵌套）无法脱离完整 Agent Turn 循环单独运行，且审批/校验门禁（Gate）与节点逻辑混杂，导致引擎内核不断膨胀。
2. **缺少跨进程重启的确定性挂起与防重放恢复**：长生命周期流程在人工审批或外部回调等待期间需要落盘检查点；若仅驻留内存或缺乏原子 `resume_token` 消费语义，进程重启会丢失状态，并发恢复则会触发重复执行或旧 token 重放。
3. **依赖边界不清晰**：如果将纯确定性业务节点、结构化 LLM 调用节点与完整 Agent 节点硬编码在同一内核中，不依赖 LLM 或完整 Agent 运行时的业务宿主也会被迫引入重依赖。

## Decision

新增 L4 层独立 crate `crates/pony-workflow`（已在 `Cargo.toml`、`scripts/check-crate-layering.mjs` 与 `scripts/check-version-sync.mjs` 登记，禁止依赖 `tauri`），以极简核心抽象承载通用工作流编排：

1. **唯一节点抽象与外部路由分离**：
   - 引擎（`crates/pony-workflow/src/engine.rs`）仅识别唯一对象安全的异步节点抽象 `WorkflowNode`（`crates/pony-workflow/src/node.rs`，使用 `Pin<Box<dyn Future + Send>>` 零 `async-trait` 依赖），返回 `NodeOutcome::Completed { output }` 或 `NodeOutcome::Suspended { reason, resume_token, payload }`。
   - 节点转移由外部 `Route` trait（`crates/pony-workflow/src/route.rs`）决定，提供 `StaticRoute`、`ConditionalRoute`、`ClosureRoute`；返回 `None` 即工作流正常终止。
   - 子图组合通过 `SubWorkflowNode` 封装为普通 `WorkflowNode`，内置 `DEFAULT_MAX_STEPS = 128` 与 `DEFAULT_MAX_DEPTH = 8` 守卫（防循环死锁与过深嵌套），子运行 ID 使用定长 `wfsub_<uuidv7>` 避免路径超长，并透传子图挂起/恢复状态。
2. **无独立 Gate 抽象，统一由 5 个宏级 HookPoint 承载**：
   - `MacroHookRunner`（`crates/pony-workflow/src/hooks.rs`）复用 `pony_protocol::unified_hooks::{HookExecutor, HookPoint, HookDecision, HookPatch}`，在 `BeforeNode`、`AfterNode`、`BeforeRoute`、`OnSuspend`、`OnResume` 五个切入点串行调度。
   - 业务审批、风控与策略门禁直接实现为 `BeforeNode` / `AfterNode` Hook，通过返回 `Deny` / `Suspend` / `Terminate` / `Patch` 控制流程。
   - `apply_macro_patches` 强制执行 `validate_hook_patch` 与保护键扫描（最大递归深度 32，禁止修改 `system_prompt` / `systemprompt`）。
3. **复用 L0 `SessionLogStore` 持久化检查点并原子防重放**：
   - 定义 `WorkflowCheckpointStore` trait（`crates/pony-workflow/src/store.rs`），提供 `InMemoryCheckpointStore`（测试/短生命周期默认）与 `SessionLogCheckpointStore`（`crates/pony-workflow/src/session_log_store.rs`）。
   - `SessionLogCheckpointStore` 复用 `pony_storage::session::SessionLogStore`，以 `workflow.*`（`workflow.snapshot`、`workflow.node_started`、`workflow.node_completed`、`workflow.node_failed`、`workflow.suspended`、`workflow.resumed`、`workflow.cancelled`）命名空间追写单行 JSONL + fsync，终态写入后自动释放 writer 与 OS 文件锁。
   - 恢复路径强制经过 `consume_resume_token` 原子校验最新 `Suspended` 快照与 token 一致性并标记已消费，杜绝并发双恢复与旧 token 重放。
4. **可选节点封装通过 Cargo feature 隔离重依赖**：
   - 默认仅提供零 LLM 依赖的 `FnNode`（`crates/pony-workflow/src/helpers.rs`，支持同步/异步 Rust 闭包，不引入独立 PTC `run_code`）。
   - `StructuredLlmNode`（封装 `pony_provider::execute_structured_output`）置于 `llm-node` feature；`AgentNode`（封装 `Recipe::headless_service()` + 不可变 `system_prompt`）置于 `agent-node` feature；三者均严格实现 `WorkflowNode`，引擎核心无特殊分支。

## Alternatives considered

- **在 `pony-agent-core` 内部扩展既有 `orchestration.rs` 承载工作流**：落选。`pony-agent-core` 已承载完整 Agent Turn、上下文压缩与团队状态，继续叠加通用工作流会破坏微内核净化目标，使仅需确定性流程或结构化 LLM 管道的宿主无法轻量化集成。
- **在引擎内建一等 `Gate` / `ApprovalNode` 节点类型与 DSL**：落选。独立 Gate 抽象会与 `pony_protocol::unified_hooks` 的决策模型（`Allow` / `Deny` / `Suspend` / `Terminate` / `Patch`）重复建模，导致微观（Agent 内）与宏观（Workflow 级）治理契约分裂；复用到 5 个宏级 `HookPoint` 保持了单一治理面。
- **为工作流单独建设 SQLite 表或专用快照文件格式**：落选。仓库已确立 `SessionLogStore` 为 append-only JSONL 真源（见 `2026-11-08-session-log-file-truth-source.md`）；另起炉灶会重复维护锁机制、撕裂尾容错与目录规范。通过 `workflow.*` 事件命名空间复用 `SessionLogStore` 同时保留 `WorkflowCheckpointStore` trait 接缝，兼顾了默认零新基础设施与未来对接 Postgres/Redis 的扩展性。
- **内置脚本沙箱（PTC / `run_code`）作为工作流计算节点**：落选。引入独立脚本运行时显著扩大安全面与维护成本；作为嵌入式 Rust 库，宿主直接以 `FnNode` 编写类型安全的 Rust 异步闭包即可覆盖确定性逻辑。

## Consequences

- **正向收益**：`pony-workflow` 默认特性下仅依赖 `pony-protocol` 与 `pony-storage`，编排逻辑与 LLM/Agent 运行时解耦；挂起与恢复在进程重启和并发竞争下具备可验证的确定性（由 `crates/pony-workflow/tests/workflow_engine_integration.rs` 覆盖）。
- **边界与约束**：引擎当前执行模型为单路径步进状态机（节点 → 路由 → 下一节点），不含内置并发 fan-out/join 调度器；若业务需要并行分支，需在单个 `WorkflowNode` 内部组合并发任务或待后续独立提案扩展。
- **治理登记**：新 crate 已纳入 `scripts/check-crate-layering.mjs`（L4）与 `scripts/check-version-sync.mjs`，受工作区版本同步与分层门禁约束。
