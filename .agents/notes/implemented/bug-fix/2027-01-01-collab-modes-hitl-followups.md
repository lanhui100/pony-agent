# Agent Note: 协作模式与持久 HITL 的实验后续修复（审批结算、Shift+Tab、中文选项、移除 /ask）

Status: implemented

## Problem

`2026-12-31` 的「协作模式三态 + 持久 HITL」更新（ADR `.agents/notes/implemented/architecture/2026-12-31-collaboration-modes-and-persistent-hitl-ask.md`，PR #400）在 2027-01-01 的现场实验中核心目标全部达成（持久待答无超时、Auto 零打断/Ask 硬拒绝/红线保留、KV-Cache 双向 99%+），但暴露 5 个缺陷/待诊断项（实验清单 `.tmp/known-issues-2027-01-01.md`）：

1. **K4（P1）**：审批弹窗未决时切到自动模式，sidecar 已切 `autonomous`，但弹窗不收起、审批不结算、会话不续轮——`collaboration_mode_set(Auto)` 只结算 `pending_asks`，不处理 pending `Approval`；TUI `sync_collaboration_mode_to_control_plane` 也只为 settled Ask 收面板/派续轮。
2. **K2（P1）**：审批弹窗（`InteractionMode::PermissionApproval`）把 `BackTab` 当成选项轮转（不判修饰键），全局模式轮转判定又排除了该模态，导致 Shift+Tab 主快捷键不可用，只剩 Ctrl+P；kitty 协议下 `Tab+SHIFT` 也未识别。
3. **K3（P2）**：审批弹窗选项带英文 enum 前缀（`AllowOnce (允许一次)` 等），与全中文界面不一致。
4. **K5（P2）**：待答面板在恢复会话时已由生命周期驱动自动重建，`/ask` 斜杠命令冗余。
5. **K1（待诊断）**：TUI 显示缓存命中率 97%，日志实测单次调用 99.3%/99.5%。

## Decision

- **K4 控制面**：`HostControlPlane::collaboration_mode_set(session, Auto)` 在退出 Plan、置 Autonomous、结算 pending Ask 之后，新增第 4 步——按会话作用域结算 pending `Approval`：以 `list_pending_approvals` 同判据（`request_kind == Approval` + 会话匹配 + `approval_is_listable`）取待决项，逐条走既有 `approve_control_request_in_session`（保留 CAS 与 kind 闸门）；单条失败跳过不中断；返回投影新增 `settledApprovals: [{requestId, runId, callId, version}]`（`Standard`/`Plan` 恒为空数组，幂等）。不写入任何 `authorize_path`/会话级授权：Auto 本身是 FullAccess + Autonomous，续轮后工具重评由既有 `autonomy_mode_auto_approve`/`FullAccess` 放行，不扩大权限（INV-1）。
- **K4 TUI**：`sync_collaboration_mode_to_control_plane` 返回 `CollaborationModeSync { settled_ask_runs, settled_approvals }`；切 Auto 且存在已结算审批时关闭覆盖层（`close_pending_request_overlay` 后仅在 `permission_state.is_some()` 时补 `cancel_permission_approval()`，避免双重 `end_overlay` 多弹一层）、清除 `is_approval` 的 `pending_request`。续轮改为**单飞延迟队列**：`sync_collaboration_mode` 不再直接发多条事件，而是按 `(kind, run_id)` 去重、保序（Ask 一条 of `last()` 在前，审批按 run 去重）入队 `TuiState.deferred_resume_turns`（`VecDeque<DeferredResumeTurn>`，`reset_session_scope`/`clear_messages` 清空），`run_id: None` 的审批不入队并立即走既有 fail-closed 提示；`drain_deferred_resume_turns` 在空闲（非流式且本会话无在飞轮次）时每次只弹一条经 `ctx.tx` 派发，主循环循环顶每轮评估以覆盖所有 `continue 'main_loop` 分支；`handle_ask_resume_turn`/`handle_approval_resume_turn` 入口加在飞守卫，忙时按 `(kind, run_id)` 去重回队不 spawn。notice 文案规则不变（`{n} 项待答`、`{m} 项待审批`，只列非零项）。
- **K2**：`is_permission_mode_shortcut` 增加 `Tab + SHIFT`（kitty 上报形态）；`should_handle_global_permission_shortcut` 将 Shift+Tab/BackTab 的放行模态扩展到 `PermissionApproval`（任务抽屉打开时仍让位）；`keys_modal.rs` 的审批分支不再处理 `BackTab` 与带 SHIFT 的 Tab（`Tab` 无 SHIFT 仍切下一项，`Up` 切上一项）。模态内 `/permission` 仍不可输入（模态设计非本次范围）。
- **K3**：审批选项标签统一为中文（`允许一次` / `本会话允许` / `拒绝执行`），`permission_panel.rs` 与 `render/panels.rs` 两处同步。
- **K5**：移除 `/ask` 斜杠命令（命令表、分发分支、状态栏/提示/快捷键文案同步去掉），保留 `Alt+A` 唤回与 `recall_pending_ask_overlay` 语义；输入 `/ask` 走既有未知命令提示。
- **K1**：确诊为口径差异而非缺陷——TUI `缓存 x%` 是会话累计 `Σcache_hit_input / Σcontext_input`，日志 `usage:openai` 是单次调用；用 live 会话 per-call 记录复算会话累计 = 97.37%（与 UI 一致），早期轮次 93.77%/98.82% 拉低累计。**不修改计算与标签**（改标签会破坏既有百分比诚实门与大量 golden 断言），诊断结论只入 backlog/ADR。

## Alternatives considered

- **K4 在 TUI 侧循环调用既有 `approve_control_request`**：否决——控制面才是三态协作模式的唯一真源，Tauri 桌面端与 CLI 也应共享同一结算语义；且 TUI 侧逐条调用会重复作用域/kind 校验。
- **K4 切 Auto 时把 pending 审批取消（Deny）而非批准**：否决——Auto 的产品语义是「不因常规审批中断」，取消会让工具以拒绝告终、模型被迫改道；取消只适用于显式拒绝/红线。
- **K4 额外写 `authorize_path(path, "read")` 再批准**：否决——Auto 的 FullAccess 已在工具重评时放行，额外写持久授权反而在用户切回审批模式后留下本不需要的越界读授权，扩大权限面。
- **K2 只保留 Ctrl+P 并提示用户**：否决——Shift+Tab 是对外宣称的协作模式主快捷键，审批弹窗恰是用户最需要立刻切到 Auto 的场景；让位 `BackTab` 后仍可用 `Up` 选上一项，无功能损失。
- **K1 把缓存百分比改成最近单次调用口径**：否决——`SessionUsageTotals::cache_hit_ratio` 的会话累计口径由既有 ADR（2026-11-12 百分比诚实）与桌面端 `HomeSidebar.vue` 同源契约冻结，单次口径会随单次抖动；差异属于可解释的口径事实而非计算错误。
- **K5 保留 `/ask` 作为 Alt+A 别名**：否决——恢复会话时待答面板已自动重建，最小化后也只需记一个键位；保留双入口只会增加文案与测试噪声。
- **K4-TUI 一次同步里对多条已结算审批立即逐条派发 `ApprovalResumeTurn`**：否决——独立审查实测该路径在「同会话多条待审批 / Ask+审批同时结算」时会向同一会话入队 ≥2 条续轮事件，而事件循环处理端没有在飞门，会并发 spawn 多个轮次线程（覆盖 `streaming_turn_id`、同 run 并发续轮、先结束的轮提前清 `is_streaming`）。改为 `deferred_resume_turns` 单飞队列 + 守卫：一次只跑一个续轮，收口后再弹下一条；代价是新状态字段与主循环一处 drain 调用。

## Consequences

- 切 Auto 时 pending Ask 与 pending Approval 走同一结算节拍：控制面返回 `settledAsks` + `settledApprovals`，TUI 收面板并续轮；审批弹窗态 Shift+Tab 与 Ctrl+P 均可用。
- `sync_collaboration_mode_to_control_plane` 返回值由 `Vec<String>` 变为 `CollaborationModeSync`（仅 TUI 内部 `pub(crate)` 接口）。
- 审批弹窗选项与待答提示文案变更；`/ask` 从命令表移除（影响 `crates/pony-tui/tests/tui_suite/slash_commands_acceptance.rs` 的清单真值与 `ask_timed_degrade_tests.rs` 的唤回用例）。
- 验证面：`crates/pony-agent-core/tests/collab_mode_auto_settlement_tests.rs`（5 passed）、`crates/pony-tui/src/tui/tests/collab_modes_followups_tests.rs`（21 passed，含单飞队列/去重/在飞守卫行为断言）、既有 `ask_timed_degrade_tests`（6 passed）/`slash_commands_acceptance`（16 passed）/`ask_user_acceptance`（11 passed）/`pony-tui --lib` 全量（603 passed）回归全绿，`npm run rust:lint` / `npm run adr:check` exit 0；backlog 批次 `20261231T171250Z-tui-3057` 五个任务已 resolve（`backlog lint` / `doctor` PASS）。
- 遗留（后续 backlog 跟进，不阻断本次）：审批弹窗按键分支与 `/ask` 未知命令路径仍只有结构性护栏（无行为 harness，靠 review）；core 单条审批结算失败跳过路径无断言。
