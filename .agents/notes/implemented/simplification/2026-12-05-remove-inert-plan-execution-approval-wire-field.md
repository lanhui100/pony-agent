# Agent Note: 移除 `PlanExecutionApproval` 惰性线缆字段（`DispatchContext` / `TurnInput` / `runtime.ts`）

Status: implemented

## Context

`B1795821777375` 指出 Plan 步骤机下线后，`governed_executor::decide_with_context` 已不再消费 `plan_execution_approval`（形参此前已改为 `_plan_execution_approval`），但 `PlanExecutionApproval` 结构体与 `DispatchContext.plan_execution_approval` / `TurnInput.plan_execution_approval` / `src/types/runtime.ts` 的 `planExecutionApproval` 以及 `docs/contracts/ts-contract.snapshot.json` 仍作为惰性字段残留在 40+ 个构造与测试触点中。

## Decision

一次性彻底移除惰性 `PlanExecutionApproval` 线缆字段及全部死形参/构造点：

1. **Rust 协议与调度层**：从 `crates/pony-tools/src/dispatcher.rs` 删除 `PlanExecutionApproval` 结构体与 `DispatchContext.plan_execution_approval`；从 `crates/pony-tools/src/governed_executor.rs` 删除 `decide_with_context` 的 `_plan_execution_approval` 死形参及调用传参。
2. **Core 运行时与宿主构造点**：从 `crates/pony-agent-core/src/agent/runtime/types.rs` (`TurnInput`) 与 `runtime/mod.rs` 删除 `plan_execution_approval` 透传，并同步清理 `crates/` 与 `src-tauri/` 共 42 个文件中的 `plan_execution_approval: None` 字面量与 `wave38_tui_workspace_contract.rs` 中的过时断言。
3. **前端类型与冻结契约快照**：从 `src/types/runtime.ts` 移除 `planExecutionApproval`，从 `docs/contracts/ts-contract.snapshot.json` 移除 `"planExecutionApproval"` 键（提交携带 `[decl-change-approved]`）。

## Alternatives considered

- **继续保留惰性字段做向后兼容**：落选——`governed_executor` 已完全不读该字段，留存只会让后续维护者误以为宿主仍需构造审批令牌并持续污染 40+ 处构造点。

## Consequences

- 正向：彻底消除跨 Rust / TS 线缆的死字段与 42 处冗余构造样板，`ts_contract_snapshot` 与实际运行语义完全一致。
- 约束：Plan 执行授权继续完全由 `ExitPlanMode` 审批或 `/plan off` 控制，不再接受旧版宿主令牌字段。

## Reintroduction conditions

仅当未来重新引入「由宿主在 `TurnInput` 之外注入一次性 `(session_id, plan_id, expires_at_ms)` 外部审批令牌」的真实需求时才可重新引入，且必须同步恢复 `governed_executor::decide_with_context` 的实际消费逻辑、前端生成路径与 `ts-contract.snapshot.json` 契约门禁。
