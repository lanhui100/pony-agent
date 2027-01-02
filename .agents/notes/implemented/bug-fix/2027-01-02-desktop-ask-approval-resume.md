# Agent Note: 桌面端 Ask User 续跑与 Host Approval Resume 接线

Status: implemented

## Problem

桌面端会话（如 `pa_01a2d55d-aa37-7733-b2f5-7e8bc8542e16`）在控制面挂起与恢复链路上存在两类缺陷：

1. **Ask User 工程文案泄漏、用户回答未展示与非 Goal 会话异常中断**：
   - 宿主发出的 `turn:suspended` 携带内部控制面占位文案（如 `Ask \`control-...\``），前端直接覆盖了助手消息正文。
   - `graph_resume_ask` 此前只触发 `resume_goal_rounds_after_host_answer`，在非 Goal 会话中会空返回而不再续跑；前端也未接管后端主动启动的续跑 turn，且未把用户的回答写入消息流与 `AskUserToolCallCard.vue`。
2. **桌面端触发 `approval_resume_unavailable`**：
   - `src-tauri/src/lib.rs` 构造 `HostControlPlaneBuilder::desktop()` 时未启用 `host_approval_resume`，桌面端也没有会话作用域的待审批列表、审批/拒绝 IPC 命令及前端审批操作栏，导致路径授权类 `Approval` 挂起直接失败中断。

## Decision

1. **控制面能力位显式开启（默认仍 fail-closed）**：
   - 在 `crates/pony-agent-core/src/agent/control_plane/mod.rs` 为 `HostControlPlaneBuilder` 新增无参方法 `with_host_approval_resume(mut self) -> Self`（默认值保持 `false`，CLI 与其他未显式开启的宿主零回归）。
   - 在 `src-tauri/src/lib.rs` 显式调用 `.with_host_approval_resume()`，并同步更新 `.dev-team/contract-matrix-approval-resume.md`（INV-2）与 `.dev-team/nfr-baseline-approval-resume.json`。
2. **会话作用域审批 IPC 与授权边界**：
   - 在 `src-tauri/src/commands/ask.rs` 注册 `control_list_pending_approvals` 与 `control_cancel_approval_request`，并与 `crates/pony-cli/src/web_rpc.rs` 保持命令面一致。
   - 审批批准路径（`control_approve_request`）强制校验 `require_ask_scope` 与 CAS 版本一致性（`resolve_cas_version`），并且**仅在** `approve_control_request_in_session` CAS 成功后才授予会话/路径权限，防止失败或竞争请求提前写权限。
   - 审批拒绝路径统一复用 core 的原子会话版 `cancel_approval_request_in_session`。
3. **Ask / Approval 续跑幂等守卫与单调 Turn ID**：
   - 在 `src-tauri/src/commands/turn.rs` 的 `graph_resume_ask` 中通过 `should_launch_ask_resume_turn` 检查 core 返回体：若返回 `resumed: false` 或含 `landed` 标记（`already_landed` / `session_injection`），严格保持幂等 no-op（写 `resumeTriggered: false`，不启动重复续跑 turn）。
   - 在 `src-tauri/src/goal_resume.rs` 为续跑 turn ID 增加 `AtomicU64` 递增序列后缀，避免同毫秒碰撞。
4. **桌面前端状态机与 UI 收口**：
   - `src/stores/runtime/turn-events.ts` 过滤 `Ask` / `Approval` 内部挂起占位文本，避免覆盖助手正文。
   - `src/stores/runtime/messages.ts` 新增 `adoptHostTurn`（带活跃 turn 守卫与 watchdog）和 `recordAskAnswerMessage`；`src/stores/ask.ts` 使用延迟导入 `runtime` 避免模块循环依赖，增加 `refreshSeq` 与会话切换守卫，并在 `WorkspaceComposer.vue` 与 `AskUserToolCallCard.vue` 呈现待审批操作栏与用户回答。

## Related

- Core 控制面构建器：`crates/pony-agent-core/src/agent/control_plane/mod.rs`
- Tauri 宿主入口与命令：`src-tauri/src/lib.rs`、`src-tauri/src/commands/ask.rs`、`src-tauri/src/commands/turn.rs`、`src-tauri/src/goal_resume.rs`、`src-tauri/src/tauri_adapter.rs`
- Web RPC 对等映射：`crates/pony-cli/src/web_rpc.rs`
- 桌面前端状态与组件：`src/stores/ask.ts`、`src/stores/runtime/messages.ts`、`src/stores/runtime/turn-events.ts`、`src/components/ask/AskUserToolCallCard.vue`、`src/components/chat/WorkspaceComposer.vue`
- 契约与基线同步：`.dev-team/contract-matrix-approval-resume.md`、`.dev-team/nfr-baseline-approval-resume.json`
- 回归测试：`src-tauri/tests/ask_approval_resume_contract.rs`、`tests/desktop-ask-approval-resume.spec.ts`

## Alternatives considered

- **将 `HostControlPlaneBuilder` 默认 `host_approval_resume` 直接改为 `true`**：会影响 CLI 及未接入审批恢复面板的宿主，导致挂起后无人恢复的死等；故保持默认 `false`，仅由桌面端通过 `.with_host_approval_resume()` 显式开启。
- **在 `control_approve_request` 中先授予路径权限再做 CAS 消费**：若 CAS 因版本冲突、跨会话或过期失败，会在未消费请求的情况下残留越权授权；故严格放在 CAS 成功后执行。
- **在 `graph_resume_ask` 中忽略 core 返回体、无条件启动续轮**：会破坏 core `graph_resume_ask` 对 `already_landed` / `session_injection` 的幂等 no-op 契约，在重试场景下触发重复模型轮与重复工具调用；故增加 `should_launch_ask_resume_turn` 守卫。

## Consequences

- 桌面端用户在 Ask User 回答后可立即看到回答记录且非 Goal 会话正常续跑，不再泄漏内部挂起文案。
- 桌面端遇到路径授权类审批请求时，可在输入框上方直接批准或拒绝并自动续跑，不再触发 `approval_resume_unavailable`。
- 所有审批 IPC 均要求显式非空 `sessionId` 与 CAS 版本号，Web RPC 与桌面 Tauri 命令面保持一致。
