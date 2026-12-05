# Agent Note: 双投递信箱控制面消费、泛化挂起与审批事件结构化决策摘要

Status: implemented

## Context

`B1796122744684`（`[P1-2]`）要求：
1. 提供带 `delivery_id` 幂等的“静默注入（不唤醒模型）”与“唤醒投递”双投递信箱，并让目标会话在回合启动时自然消费积压信箱消息；
2. 泛化 `pending_asks` 支持外部事件等待（`ExternalEvent`）与子任务等待（`SubtaskWait`），并与权威运行状态机 `WaitingExternal` 精确对齐；
3. 事件流强制携带 `decision / milestone / detail` 三级注意力标签，且审批事件与待审批投影强制携带结构化决策摘要（`DecisionSummary`）。

## Decision

1. **双投递信箱控制面闭环（`crates/pony-agent-core/src/agent/control_plane/{mod.rs, agent_state_commands.rs}`）**：
   - 新增 `HostControlPlane::deliver_mailbox_message(request)`：走 `SessionMailbox::deliver`（`delivery_id` 幂等、`WakeExecute` vs `SilentInject`、steer 插队与有界背压），并按 `should_wake` 自动在 `event_bus` 发布带 `Milestone` / `Detail` 分级标签的 `mailbox:delivered` 控制面事件；
   - 新增 `HostControlPlane::drain_mailbox_context(session_id)` 与 `inject_mailbox_into_turn_input(&mut TurnInput)`，并在 `start_turn_stream` / `start_turn_stream_checked` 入口自动消费并前置注入 `[Inbox Messages]`，同时保留用户原始 `display_message` 不污染界面展示。
2. **泛化挂起恢复（`crates/pony-protocol/src/control_types.rs` + `crates/pony-storage/src/ask_persistence.rs` + `runtime/turn_control.rs` + `agent_state_commands.rs`）**：
   - 扩展 `PendingControlRequestKind` 新增 `ExternalEvent`（`external_event`）与 `SubtaskWait`（`subtask_wait`），通过 `serde_json` 零迁移兼容 `AskPersistenceStore`（SQLite 与内存实现）；
   - `HostControlPlane::get_agent_state_at` 将 `ExternalEvent` / `SubtaskWait` 待决记录准确映射为 `AgentRuntimeStateKind::WaitingExternal`（`phase_detail = waiting_external_event | waiting_subtask`），而 `Interaction` / `Approval` 继续映射为 `WaitingApproval`。
3. **结构化决策摘要（`crates/pony-protocol/src/attention.rs` + `turn_stream_types.rs` + `control_plane/mod.rs`）**：
   - 新增 `DecisionSummary { summary, risk_level, target, recommended_action }` 与 `DecisionSummary::for_approval(descriptor_id, prompt, options)`；
   - `TurnStreamEvent` 追加可选字段 `decision_summary`（wire `decisionSummary`，`#[serde(default, skip_serializing_if = "Option::is_none")]`，向后兼容）；
   - `approval_pending_projection` 强制附加 `attentionTier: "decision"` 与 `decisionSummary`（仍严格不包含 `nonce` / `finalArgsDigest` / `policyDigest`）。

## Consequences

- **正向**：外部系统与编排层可通过 `deliver_mailbox_message` 实现幂等静默塞纸条或唤醒投递，并在下轮自动注入模型上下文；外部事件与子任务挂起持久化后重启可恢复为准确的 `WaitingExternal` 态；审批投影与事件流具备统一结构化决策摘要与三级注意力标签。
- **边界**：`ExternalEvent` / `SubtaskWait` 目前在 `turn_control::should_fail_unrecoverable_suspension` 中保持 fail-closed，避免被误走人工 Ask 续轮路径。

## Alternatives considered

1. **新建独立的 `pending_external_waits` 数据库表而非泛化 `pending_asks`**：会分裂 CAS 版本/nonce 校验与按 `session_id` 恢复/GC 链路。在 `PendingControlRequestKind` 扩展 `ExternalEvent` / `SubtaskWait` 复用既有 CAS 与恢复不变量，改动最小且零迁移风险。
2. **仅在前端根据 `prompt` 正则猜测审批风险等级**：会导致 TUI/桌面/HTTP/SSE 各端口径漂移。将 `DecisionSummary::for_approval` 沉淀在 `pony-protocol/src/attention.rs` 作为唯一真源，各宿主直接消费。

## Reintroduction conditions

若未来引入独立的多租户外部回调网关需要按 `webhook_token` 索引外部等待记录，可在 `AskPersistenceStore` 上追加按外部关联键查询的辅助索引，无需推翻 `PendingControlRequestKind` 枚举契约。

## Verification

- `cargo test -p pony-protocol --lib attention`
- `cargo test -p pony-agent-core --lib mailbox`
- `cargo test -p pony-agent-core --test p1_primitives_b`（含 `p1_2_deliver_mailbox_message_emits_tiered_event_and_drains_into_context` 与 `p1_2_generalized_pending_ask_external_event_maps_to_waiting_external_and_decision_summary`）
- `cargo check -p pony-tui -p pony-cli --all-targets`、`size:check`、`adr:check`、`rust:lint`、`backlog lint/doctor/verify-archive` 全绿。
