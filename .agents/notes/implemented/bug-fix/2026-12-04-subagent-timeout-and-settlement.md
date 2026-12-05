# Agent Note: 子智能体取消默认 120s 硬超时并打通后台结算回传与控制面

Status: implemented

## Problem

在会话 `pa_01a2409d-f2c1-7273-a21f-8dd647b2e24f` 的实战排查中，主会话以 `run_in_background=true` 并行派发 4 个修复测试类型错误的 `subagent` 后全部失败，主会话却继续 `sleep` 轮询 10 分钟直至用户手动取消。根本原因有二：

1. **硬编码 120s 壁钟超时**：`crates/pony-agent-core/src/agent/orchestration.rs` 写死 `SUBAGENT_TURN_TIMEOUT_MS = 120_000`，且 `SubagentArgs` 与协议层工具 schema 均未暴露可选 `timeout_ms` 覆盖。单个编码子智能体执行一次 `vue-tsc`（60–90s）叠加多轮 LLM 往返即稳定撞上 `subagent_timeout`。
2. **后台 `subagent` 发后即忘与控制面割裂**：`run_in_background=true` 结算后只更新内存状态并 `eprintln!` 丢弃结果，既不回传父会话也不唤醒 TUI；同时 `list_agents` 只返回团队成员不含子智能体运行记录、`wait_agent` 不感知运行中子智能体、`interrupt_agent` 也无法按 `subagent_id` 取消。

对比并行参考仓库 `deepseek-harness`（`packages/subagent/subagent/src/manager.ts`、`packages/subagent/tool-subagent/src/index.ts`、`packages/subagent/tool-subagent-control/src/`），成熟模型为：子智能体默认不设短壁钟硬超时、后台结算通过统一通知自动唤醒父会话、控制工具统一查询与中断。

相关既有决策：
- [`2026-11-25-tui-drawer-ux-and-subagent-visibility`](../feature/2026-11-25-tui-drawer-ux-and-subagent-visibility.md)（引入 `SubagentRunRecord` 与 `subagent_runs` 进程内花名册）
- [`2026-11-13-subagent-session-binding-and-trace-parenting`](2026-11-13-subagent-session-binding-and-trace-parenting.md)（统一预分配 `subagent_id` 与父会话归属）

## Decision

1. **取消默认壁钟硬超时并开放可选 `timeout_ms`**：
   - 将 `crates/pony-agent-core/src/agent/orchestration.rs` 的默认超时改为 `DEFAULT_SUBAGENT_TURN_TIMEOUT_MS = 0`（`0` 表示不设壁钟硬超时，由取消令牌与步数/Token 预算兜底），`SubagentArgs` 新增可选 `timeout_ms: Option<u64>`（`crates/pony-protocol/src/tool_contract/schema.rs` 的 `TOOL_SUBAGENT` 同步暴露）。
   - `crates/pony-agent-core/src/agent/subagent_runtime.rs` 的 `HostTurnEngine::run_turn_with_request` 仅在 `request.timeout_ms > 0` 时建立 `deadline` 并维持既有 `subagent_timeout` 错误契约。
   - **连带影响（teammate 驱动路径同样归零）**：`orchestration.rs` 的 `drive_teammate_turn_in`（队友消息驱动回路）与同步/后台两条 `subagent` 路径共用同一常量，故 teammate turn 也从 120s 壁钟改为不设上限。这是**刻意为之**而非遗漏：队友 turn 跑的是同类长耗时编码任务（一次 `vue-tsc` 60–90s 叠加多轮 LLM 往返），保留 120s 会让同一个缺陷从子智能体平移到队友身上；且队友已有 `interrupt_agent` + `take_interrupted` 检查点作为终止手段，不依赖壁钟兜底。代价是队友 turn 失去「必定终止」的最后防线，改由取消令牌、步数/Token 预算与人工中断共同兜底——该取舍与 `subagent` 侧完全一致，不单独为 teammate 保留短超时。
2. **后台结算回传与 TUI 自动唤醒父会话**：
   - 扩充 `SubagentRunRecord`（`finished_at_ms`、`output_preview`），在 `orchestration.rs` 新增按 `parent_session_id` 分区的 `subagent_settlements` 队列与格式化纯函数 `format_subagent_settlement_message`；后台线程无论成功、超时、取消或失败，均写入 `subagent_settlements` 并向 `"lead"` 收件箱追加通知，随后调用 `bump_team_activity()`。
   - `crates/pony-tui/src/tui/queue.rs` 新增 `enqueue_subagent_settlement_notice`（队列满时合并末尾结算通知避免丢消息）；`crates/pony-tui/src/tui/event_loop/mod.rs` 在主会话视图下轮询消费 `drain_subagent_settlements_for_session` 并复用既有 C15 派发闸门在空闲时自动提交唤醒父会话（流式/有草稿时自动排队）。
3. **统一 `list_agents`、`wait_agent` 与 `interrupt_agent` 控制面**：
   - `SubagentTurnEngine` 新增默认方法 `cancel_session(&self, session_id: &str) -> bool`，`HostTurnEngine` 通过活跃取消令牌表 `active_cancellations` 与 `cancel_tree` 支持按 `subagent_id` 立即取消，且 `run_turn_with_request` 轮询检查 `turn_cancel.is_cancelled()`。
   - `ListAgentsResult` 新增向后兼容字段 `subagents: Vec<SubagentRunRecord>`（仅 `list_agents_for_session` 与 `execute_list_agents` 带会话上下文时填充；全局 `list_agents()` 保持空）；`wait_agent_for_session` 同时监听当前会话的运行中子智能体并在结算时由 `bump_team_activity()` 唤醒；`interrupt_agent_as` 支持传入 `subagent_id` 触发引擎取消并更新状态。
4. **提示词约束禁 `sleep` 轮询**：
   - 更新 `crates/pony-tools/src/system_prompt_template.rs` 的 `TEAM_POLICY_TEMPLATE` 与冻结快照 `crates/pony-agent-core/tests/fixtures/team_policy_prompt.txt`，明确要求后台 `subagent` 无需 `Run("sleep ...")` 轮询，可等待自动结算唤醒或用 `list_agents(wait_ms=...)` 阻塞等待。

## Alternatives considered

- **仅把 `SUBAGENT_TURN_TIMEOUT_MS` 调大到 5 分钟或 15 分钟**：仍无法解决后台 `subagent` 完成后主会话收不到结果、被迫 `sleep` 盲等的问题，且复杂任务仍可能撞上固定上限。
- **后台结算直接由 `orchestration.rs` 驱动父会话 `AgentRuntime`**：`pony-agent-core` 编排层不持有 TUI 正在流式渲染的宿主 `AgentRuntime` 实例，直接重入构造 runtime 会与 TUI 持有状态竞争写锁；通过 `subagent_settlements` + TUI C15 派发队列唤醒复用同一单飞通道，更安全且无竞态。
- **要求模型每次手动调用 `drain_inbox(target="lead")`**：实测中主模型在未收到触发前不会主动去读信箱，仍会用 `sleep` + `git status` 轮询，必须由宿主事件循环自动注入结算通知。
- **为 teammate 保留独立的 120s 壁钟常量（`TEAMMATE_TURN_TIMEOUT_MS`）**：否决。队友 turn 与子智能体 turn 跑的是同类长耗时任务，保留 120s 等于把同一缺陷平移到队友路径，且会让「超时口径」出现两份真值、后续调参需改两处。队友侧的终止手段（`interrupt_agent` + `take_interrupted` 检查点 + 取消令牌 + 步数/Token 预算）已足够，不需要壁钟作为最后防线。

## Consequences

- 后台长耗时编码/检查子智能体不再因 120s 硬限制被集体强杀；正常结束后 TUI 自动将结果或错误回传给父会话，显式传 `timeout_ms` 时仍保留原有的 `subagent_timeout` 门禁。
- 全局无参 `list_agents()` 与 `wait_agent()` 保持原有库层语义不被既有集成测试破坏，只有带会话上下文的工具执行层与 `*_for_session` 接口返回并等待当前会话子智能体。
- 阶段 2（`B1796393376646`）已一并落地：
  - `crates/pony-provider/src/provider/{http_client.rs, client.rs, mod.rs, retry_ops.rs}` 与 `retry.rs` 引入线程级取消作用域 `enter_http_cancellation_scope()`，将 `CancellationToken` 接入全部同步/流式 HTTP send+read、SSE 流读取及重试退避等待（取消后立即 drop `reqwest` future 断连并返回不可重试的 `provider_stream_cancelled` 错误，消除最长 40s 退避或 300s 读超时拖尾）。
  - `crates/pony-agent-core/src/agent/runtime/{turn_sync.rs, turn_stream.rs}` 与 `crates/pony-storage/src/session/store.rs` 在同步/子智能体 step 边界发射带 `tool_activities` 的 `turn:trace` 并幂等 upsert `running` 态 `normalized_turn_traces`；首跳及工具轮失败/取消统一落盘单条 `failed` trace（按 `turn_id` 原地去重，且跳过 Ask `SUSPENDED_TURN_PHASE` 暂停态避免污染会话历史）。
