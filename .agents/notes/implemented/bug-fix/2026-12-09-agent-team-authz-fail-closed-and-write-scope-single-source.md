# Agent Note: Agent Team 授权面 fail-closed 与写域匹配单源收口

Status: implemented

## Problem

对 TUI 会话 `pa_01a2564b-7d84-7b30-b1c1-ae3e79e1261f`（「审核Agent Team能力与风险」）的实证审计暴露两类问题：

1. **授权面 fail-open**：`TEAM_STATE` 是进程级静态量（`crates/pony-agent-core/src/agent/orchestration.rs` 的 `static TEAM_STATE`），桌面端可同时开多个会话，但模型可见的团队工具没有做宿主会话归属校验：
   - `TeamCaller::from_session` 对任何反查不到成员登记的 session 一律 fallback 为 `lead()`，**未知即最高权限**。典型触发：引擎回传了与 `register_teammate` 预分配值不同的 session id（`set_teammate_session` 无条件覆盖），或映射被覆盖。
   - `list_agents` 工具调的是无参 `list_agents()`，只对 `subagents` 做了会话过滤，**队友名册原样返回**（库层 `list_agents_for_session` 存在但工具面没走）。
   - `send_message` / `interrupt_agent` 只校验「target 是否在成员表」，不校验 target 的宿主归属 ⇒ 会话 A 的模型可给会话 B 的队友投递消息触发其 turn，或把它打断。
   - `team_task_list` 同理：会话 A 能读到会话 B 的任务 subject / description / owner。
   - `team_task_update_as` 先比 CAS revision 再判授权，未授权调用者可凭错误文本区分「revision 不匹配」与「无权限」。

2. **写域匹配语义漂移且不通配**：写域有两处消费方——工具级实时拦截（`crates/pony-tools/src/tools/paths.rs` 的 `enforce_allowed_write_scopes`）与回合后置 git 校验（`crates/pony-agent-core/src/agent/subagent_runtime.rs` 的 `rel_path_matches_write_scopes`）——各自实现了一份同构逻辑，都只做 `rel.starts_with(scope_path)` 字面前缀匹配。模型按惯例写的 `.dev-team/audit-agent-team/**` 里的 `**` 被当作一个字面路径段，**永远匹配不上真实文件**：该会话里两个 teammate（scout / verifier）连自己写域内的 `capability-matrix.md` / `test-receipts.md` 都被判 `write_scope_violation`，Lead 只能自己 `claim(owner=lead) + complete` 补完，任务板 owner 失真；第三个任务直接绕回一次性 `subagent`。

相关既有决策：
- [`.agents/notes/implemented/architecture/2026-12-03-subagent-boundary-controls.md`](../architecture/2026-12-03-subagent-boundary-controls.md)（引入写域硬拦截与 Git 快照检查）
- [`.agents/notes/implemented/bug-fix/2026-12-08-agent-team-p0-write-scope-inbox-streaming.md`](2026-12-08-agent-team-p0-write-scope-inbox-streaming.md)（排除并发队友写域、收紧重放白名单）

## Decision

1. **写域匹配收口为单源**（`crates/pony-tools/src/write_scope_match.rs`，新增）：
   - 语义真源只有一份，两处消费方都改为薄转接。**支持结尾 `/**`**（该目录及其下任意深度）；不支持 `*` / `?` / 字符类 / 中间 `**`——出现即 `normalize_write_scope` 返回 `Err`，要求调用方显式拒绝该写域，而不是静默降级成字面量（静默降级正是本次要修的缺陷形态）。
   - 不含通配的目录前缀语义**逐字不变**（`src/agent` 仍表示该目录及其下），向后兼容是硬约束。
   - 拒绝面不变：绝对路径 / `..` / 盘符 / `.` / 空串不匹配；`.tmp/worktrees` 恒拒、受控 `.tmp` 恒允。
   - `allowed_scopes` 为空 ⇒ 不匹配任何路径（调用方按严格只读解释）。

2. **身份确证位 + fail-closed 授权门**（`orchestration.rs`）：
   - `TeamCaller` 增加 `resolved: bool`。`from_session` 区分三种情形：命中成员登记 ⇒ 该队友（`resolved = true`）；反查不到但 id 形如队友子会话（`team-*` 前缀，与 `register_teammate` 的 `team-{target}-{8hex}` 同源）⇒ **身份未确证**（`is_lead = false, resolved = false`）；反查不到且非队友会话形态 ⇒ 宿主主会话本身，仍按 Lead。
   - 新增 `TeamCaller::require_resolved()`，接入 `register_teammate` / `interrupt_agent_as` / `team_task_create_as` / `team_task_update_as`。未知身份不再被当作 Lead 放行。
   - `team_task_update_as` 的 `require_resolved` 置于 CAS revision 校验**之前**（授权前置），消除错误文本的信息泄露。

3. **跨会话归属门**（`orchestration.rs` 的 `ensure_target_in_caller_host`）：
   - 规则：调用者宿主未知 ⇒ 拒绝；目标为 `lead` 伪成员 ⇒ 放行（无独立会话，不存在跨会话语义）；目标无宿主登记 ⇒ 拒绝；目标宿主 ≠ 调用者宿主 ⇒ 拒绝。
   - 新增模型可见入口 `enqueue_message_in_host` / `send_message_in_workspace_for_host` / `interrupt_agent_as_for_host`，工具层（`tools_orchestration.rs`）的 `send_message` / `interrupt_agent` 全部改走带归属的入口。
   - **库层入口保留既有语义**：`enqueue_message` / `send_message_in_workspace` / `interrupt_agent_as` 无宿主上下文（内部自投、驱动回执、settlement、派生初始 prompt、既有库层调用方），不在无上下文处默认拒绝——归属判定只能在拿得到调用者宿主会话的工具层做。
   - `list_agents` 工具改走 `list_agents_for_session`；`team_task_list` 工具改走 `team_task_list_for_session`。
   - `interrupt_agent_as_for_host` 的 subagent 分支与队友分支统一用归一化 target 匹配（此前 subagent 用未归一化 `raw_target`，同一 target 文本在两条分支匹配结果可能不一致）。

## Alternatives considered

- **写域通配用完整 glob（引入 `globset` 匹配器）**。落选：写域是安全边界，完整 glob 的语义面（`**` / `*` / `?` / `[]` / `{}` / 转义）会把「模型写了一个我们没定义过的模式」变成静默通过或静默不匹配；只支持结尾 `/**` 且对其余通配**显式报错**，让「语义未定义」无法伪装成「已生效」。
- **在库层入口（`enqueue_message` 等）默认拒绝无宿主上下文的调用**。落选：内部自投（驱动循环回执、settlement、派生初始 prompt）与既有库层调用方都拿不到宿主会话，首轮即造成 14 条团队回归红；归属判定必须放在工具层。
- **`from_session` 未知 session 一律拒绝（含宿主主会话）**。落选：宿主主会话本身在 `teammate_sessions` 表中天然没有登记，一律拒绝会直接打断正常编排。用 `team-` 前缀区分「形如队友却查不到」与「宿主本身」是当前可得的最小判据。
- **把 `TEAM_STATE` 事件溯源化（对齐 dsh 的 Lead Session 日志 + 投影）**。落选本波次：那是状态承载根的改造，须单独立项并双写过渡；本波次先用归属门把跨会话触达面封死。

## Consequences

- **正向**：模型可见的团队工具不再跨会话触达他人队友/任务；身份未确证的调用者不再被当 Lead 放行；`write_scopes` 里的 `**` 按目录递归生效，队友不再因自己写域内的文件被判越界。
- **兼容**：`TeamCaller` 新增字段（构造方需补 `resolved`）；库层入口语义不变；不含通配的写域前缀行为逐字不变。
- **验证**：`cargo-lane test -p pony-tools --lib write_scope` 16 passed（含 7 条新单测 + 9 条既有写域回归）；`test -p pony-agent-core --test runtime_suite team -- --test-threads=1` 52 passed / 0 failed（含 3 条新对抗用例：身份未确证不得派生/中断、宿主会话仍为 Lead、跨会话名册/投递/中断/无主/未知调用者五路全拒）；`test --lib orchestration` 44 passed；`test --test subagent_boundary_controls_test` 14 passed（含 `run_command` 绕过检测仍生效）；`test --lib` 540 passed / 0 failed。
- **已知遗留**：`MAX_TEAM_MEMBERS=16` 无移除 API，进程级状态使团队用例共享名额（新增成员用例会挤占既有用例，本次已改为优先复用已登记成员）；回合后置 git 差集检查的归因问题**已由** [`.agents/notes/implemented/bug-fix/2026-12-09-write-scope-attribution-tiering.md`](2026-12-09-write-scope-attribution-tiering.md) 收口（隔离 worktree 硬失败 / 共享工作区降级告警）。
- **测试纪律**：在 Agent Team 编排环境内跑测试必须 `env -u GIT_AUTHOR_NAME -u GIT_AUTHOR_EMAIL -u GIT_COMMITTER_NAME -u GIT_COMMITTER_EMAIL`，否则 `teammate_git_identity_test` 假红。
