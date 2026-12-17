# ponycli 组合式能力装配实现对抗审查报告（PR #306，2026-12-17）

> 审阅对象：分支 `feat/ponycli-composable-capability-refactoring`（审阅锁定 tip `4176b61f`，基线 `origin/main@6b3441c2`）→ **PR #306**；报告收口推送时远端已新增 `68947255 fix(runtime): pass cancellation through tool recovery stream...`（触及 `tool_recovery.rs` / `turn_stream.rs` / 新增 `cancel_and_recovery.rs` 测试，未纳入本次审查范围，建议复审补看）。
> 审阅方式：agent team 四路只读对抗审查（A 策略契约与配方/CLI、B 工具安全与权限、C 运行时与回归、D 验证证据与治理）+ Lead 定点复核与真实命令 / CI 证据；审查期间未修改任何源码，本报告随分支留档。
> 审阅日期：2026-12-17。
>
> **结论：不通过（Request changes）。**
> 实际 CI 三门红：`governance`、`verify-linux`、`verify-win` → 聚合 `verify` 红（fail-closed）→ PR `mergeStateStatus = BLOCKED`；PR 描述声称的「Repo gates PASS / clippy 0 新警告 / dual-track reviews all PASS」与实际证据不符。代码面另有两项 P1（扩展工具遥测误标为 `Run`、治理链合成 DispatchContext 丢失 turn 权威类别）与多项 P2。另有两项用户点名要求纳入审查的过程工具缺陷（§一.4–§一.6），其中「上游 429/SSE 失败却显示空闲（inactive）」已定位到仓内根因并实测复现。

---

## 一、阻断项（P1，按严重度）

### 1. `clippy-baseline-ratchet-growth`（CI verify-linux / verify-win 红）

- **事实**：本地 `npm run rust:lint` **exit 1**：

  ```
  [clippy-baseline] 实测 3037 / 基线 3684　新增/恶化 54　可瘦身 167
  [clippy-baseline] FAIL：以下键是基线没有、或计数已恶化的（存量不判红，新增必红）
    + missing_debug_implementations  crates/pony-tools/src/capabilities/builtin.rs  live 10 / base 0
    + clippy::fn_params_excessive_bools  crates/pony-tools/src/governed_executor.rs  live 5 / base 0
    + clippy::fn_params_excessive_bools  crates/pony-tools/src/path_permission.rs  live 4 / base 1
    + missing_debug_implementations  crates/pony-tools/src/capabilities/mod.rs  live 3 / base 0
    + missing_debug_implementations  crates/pony-agent-core/src/agent/capabilities/mod.rs  live 3 / base 0
    + clippy::allow_attributes[_without_reason]  crates/pony-tools/src/governed_executor.rs  live 2 / base 0
    + clippy::as_conversions  crates/pony-tools/src/capabilities/git_read_extensions.rs  live 2 / base 0
    + clippy::fn_params_excessive_bools  document_conversion.rs / image_artifact.rs / tools/prompt_contract.rs / acp/handlers.rs / tools_orchestration.rs / invocation_mode.rs
    + clippy::allow_attributes  workspace_hotloader.rs / agent/context.rs / context_compaction_prefix.rs / skill_invocation.rs / subagent_runtime.rs / tools_orchestration.rs
    …… 另有 34 条
  ```
  同一失败在 CI `verify-linux`（run `49954624944`）与 `verify-win` 两侧复现。本机日志：`/tmp/rust-lint.log`。
- **违背**：AGENTS.md 门禁「Rust lint 棘轮（clippy 在册）：新增/恶化非零退出」；PR 描述「cargo clippy … 0 new warnings」口径与棘轮门不一致（`--no-deps` 单 crate 口径 ≠ 仓库全量基线口径）。
- **修复验收**：`npm run rust:lint` exit 0。按门禁提示优先改代码：新增 pub 类型补 `Debug`；多布尔函数改具名结构体/枚举；`#[allow(...)]` 改 `#[expect(..., reason = "...")]`；`as` 转 `try_from`；只对确属口径变化的部分走 `rust:lint:update` 并说明理由。
- **最小验证**：`npm run rust:lint`；或 CI 重跑 `verify-linux` / `verify-win`。

### 2. `backlog-record-missing-required-fields`（CI governance 红）

- **事实**：`bash .meta/gates/backlog-gate.sh` **exit 1**：

  ```
  [backlog-lint] B1797419400001 in_progress 必填 owner
  [backlog-lint] B1797419400001 in_progress 必填 touched_paths（≥1 个仓内相对路径）
  [backlog-lint] B1797419400001 记录为 in_progress 但缺少租约锁文件（疑似手动改状态）
  [backlog-lint] FAIL（3 项）
  ```
  CI `governance`（run `49954624957`）报前 2 项 + FAIL。落盘记录 `backlog/log/20261216T111000Z-agent-ponycli-cap.jsonl:2` 的 `record` 只写了 `write_scopes`，没有 `owner` 与 `touched_paths`。
- **违背**：AGENTS.md 常载命约 5（非平凡交付必须 backlog 留痕）与 backlog v3 schema（`in_progress` 必填 owner / touched_paths / 租约）；`backlog-gate` 为仓库必需门。
- **修复验收**：按 backlog v3 契约补齐 `owner`、`touched_paths`（真实变更路径，≥1 条），按流程走 start/租约；`bash .meta/gates/backlog-gate.sh` exit 0；CI `governance` 转绿。

### 3. `ci-verify-aggregate-red-blocks-merge`

- **事实**：`gh pr checks 306`：`governance fail`、`verify-linux fail`、`verify-win fail`、`verify fail`（`[verify-ci-gate] FAIL: … verify-linux=failure verify-win=failure`）；`Pony Agent Review skipped`；`gh pr view 306 --json mergeStateStatus` → **`BLOCKED`**。
- **说明**：CI 未全绿前 PR 无法合并，且 `verify` 失败使 LLM 审查段被跳过，PR 当前「无人审、不可合」。本 PR 还命中红线路径 `crates/pony-tools/src/governed_executor.rs`、`crates/pony-tools/src/path_permission.rs`（`.github/redline-paths.txt`），全绿后仍须人工确认合并、不自动合并。
- **修复验收**：修复第 1、2 项后 CI 全绿；人工确认红线合入。

### 4. `extension-telemetry-mislabeled-as-run`（代码 P1，队友 A 报出、Lead 复核确认）

- **位置**：`crates/pony-protocol/src/telemetry.rs:428,454,630,698`；契约 `docs/architecture/ponycli-composable-capability-refactoring-plan.md:174`。
- **事实**：四处 `TurnToolActivity.name` 仍调用 `model_visible_tool_name(&active_call.name)`，而 `crates/pony-protocol/src/tool_contract/names.rs:331-335` 对未登记名称回落 `.unwrap_or("Run")`；本 PR 新增的扩展工具 `GitLog/GitShow/GitStatus/GitRevParse/GitMergeBase` 不在该表（`names.rs:264-330`），实测 `model_visible_tool_name("GitLog") == "Run"`。
- **违背**：方案 §3.2 Step 3 明令「遥测/trace 展示侧统一调用 `product_visible_tool_name(name)` 或 `descriptor.model_name`，**严禁**走遗留 `model_visible_tool_name`（避免 `names.rs:334` 的 `.unwrap_or("Run")` 误记为 `Run`）」。现有 `wave2_capabilities_and_recipes_contract.rs:212-223` 只断言 `product_visible_tool_name` 原样返回（同义反复），未覆盖真实 telemetry 路径。
- **修复验收**：四处改走 `product_visible_tool_name`/descriptor.model_name（`display_name_zh` 同步兜底）；新增断言扩展工具在 `tool_activities_running/after_result` 中保留真名、不得出现 `Run`。
- **验证**：`rg -n "model_visible_tool_name\\(" crates/pony-protocol/src/telemetry.rs`；新增/跑 `wave2` telemetry 断言。

### 5. `synthetic-dispatch-context-drops-turn-authority`（代码 P1，队友 B 报出、Lead 复核确认；基线存在 fail-open，本 PR 改动仍固化）

- **位置**：`crates/pony-tools/src/governed_executor.rs:832-841`；`crates/pony-tools/src/tools/misc.rs:117-126,203-240`；`crates/pony-tools/src/dispatcher.rs:110-121`。
- **事实**：本 PR 在 `RouterPrimitiveHandler` 新合成 `DispatchContext { execution_policy: Some(policy.clone()), ..Default::default() }`。`DispatchContext::default()` 的 `turn_kind` 是 `TurnKind::DirectHuman`、`host_control_available` 是 `true`；`misc.rs:execute_create_goal`（及 update_goal 等）只在 `dispatch_context` 为 `Some` 时检查 `turn_kind.is_direct_human()`，因此真实治理链 `GovernedToolExecutor → dispatcher → RouterPrimitiveHandler → ToolRouter` 中 `goal_action_unauthorized` 门禁永不触发：AskResume/ApprovalResume/SubAgent/GoalRound 轮次仍可创建/暂停/恢复/编辑目标。既有 O4 测试只直调 `ToolRouter::execute_with_context`，未覆盖 governed 路径。
- **说明**：基线 `origin/main` 的 `RouterPrimitiveHandler` 未传 `dispatch_context`（`None`，同样跳过检查），属既有 fail-open；本 PR 在改动该桥接时把它固化成「伪 DirectHuman」，与新契约「权威类别只认宿主注人」相悖。
- **修复验收**：`PrimitiveToolHandlerRequest` 透传 `turn_kind`（及 `acp_permission` 等缺项）或让 RouterPrimitiveHandler 携带原始 dispatch 事实；补 governed 路径的负样本测试（`TurnKind::SubAgent/GoalRound/AskResume` 调 `create_goal`/`update_goal` 必须 `goal_action_unauthorized`）。
- **验证**：`wave36`/O4 治理链测试；或 `cargo test -p pony-tools --lib goal`。

### 6. `teammate-failure-reported-as-inactive`（用户点名纳入；实测复现 + 仓内根因定位）

- **契约**：`crates/pony-tools/src/system_prompt_template.rs:61` 规定 `list_agents` 语义：`inactive` = 上一轮正常收口，`failed` = 上一轮返回错误（读 `last_error`）；`TeammateStatus` 见 `orchestration.rs:291-308`。
- **实测事实 ①（首轮 4 名 `gemini-app2api/gemini-neon` 队友）**：spawn 后约 10–30s 结束。`list_agents` 返回 `status:"inactive"`、`finished_at_ms` 有值、**无 `last_error`**、`is_driving:false`；Lead 收件箱却收到 8 条 `Teammate '<name>' finished turn: provider ponyllm 处于限流冷却中（quota）… retry_after=…；provider_cooldown_active=short_circuit`（例 `msg-1793910e-f0d5-4fcf-ac47-424de77fe271`、`msg-a676a8b8-e8de-4719-8183-5e9d9920c064`）以及 `runtime-core` 的 HTTP 429 `NATIVE_QUOTA_INSUFFICIENT`（`msg-c38a00d3-4a8a-4a0a-a0db-d75eb83a64c2`）。
- **实测事实 ②（第二轮 deepseek 队友 `d-verify-ds`）**：运行 169061ms 后失败，收件箱通知 `读取 provider SSE 流失败: error decoding response body; elapsed=169061ms; parsed_bytes=68023`（`msg-4ac43bca-b0ca-400a-a95d-968fc2de2833`）；`list_agents` 仍 `inactive`、无 `last_error`，结算通知写「状态：已完成」。
- **仓内根因（队友 A 定位、Lead 复核）**：`crates/pony-agent-core/src/agent/subagent_runtime.rs:1037-1052` 在 `turn_result.phase == "failed"` 时只把 `SubagentTrackingOutcome` 记为 `Failed`，但仍返回 `Ok(SubagentRunOutcome { … })`；调用方 `orchestration.rs:2845-2913` 的 `match … Ok(outcome)` 分支据此走成功收口 → `set_teammate_status(target, TeammateStatus::Inactive)` 且 `set_teammate_error(target, None)`，直接清空失败原因。`orchestration.rs:2857-2858` 的 `Failed + last_error` 分支只在 `run_turn_request_catching_panic` 返回 `Err` 时触发，`phase=="failed"` 被包装成 `Ok` 后永远走不到。属存量（`origin/main` 同形），但正是本次现象根因。
- **风险**：Lead/编排层把上游失败误判为「空闲可复用」，失败信号只在收件箱出现一次；本次第一轮 4 路静默空转。
- **修复验收**：`phase=="failed"`（及 SUSPENDED 之外的错误态）必须让驱动返回 `Err` 或显式 `Failed`，`list_agents`/结算通知显示 `failed` 且带 `last_error`；补负样本测试（模拟 provider cooldown/SSE 截断与 `phase="failed"`）断言不是 `inactive` 且 `last_error` 非空。
- **验证**：`cargo test -p pony-agent-core --lib teammate`（新增用例）+ 手工模拟。

### 7. `teammate-team-tools-unavailable`（用户点名纳入的过程问题连带发现）

- **事实**：第二轮 4 名 deepseek 队友全部无法调用 `team_task_update` / `send_message`：其 runtime 中 `ToolSearch` 查询返回 `{"candidateCount":0,"candidates":[]}`（见各队友会话记录第一条）；因此 4 个共享任务始终 `pending` 无人认领、Lead 收不到队友 `send_message`；队友 A/B 完成后只能把完整报告写进最终响应，且驱动状态长期停在 `running`，直到 Lead `interrupt_agent` 才在结算通知/收件箱吐出报告（A/B 报告由 Lead 从 `~/.local/share/PonyAgent/session-logs/--home-dm-pony-agent--/team-*-ds-*/session.jsonl` 与收件箱核取）。
- **风险**：任务看板与消息流形同虚设；队友产出无法按契约回流，Lead 只能靠中断与翻日志兜底；共享任务「owner/write_scopes」协作元数据全部失效。
- **修复验收**：队友默认工具面必须注册 `team_task_update` / `team_task_list` / `send_message` / `list_agents`（或明确标注只读审查队友的工具白名单）；补一条 spawn 后"队友能认领任务并 send_message 回报 lead"的契约测试。

### 8. `lead-model-tier-overprovision`（用户点名纳入；派发模型选择缺陷）

- **事实**：Lead 首次 `spawn_teammate` 传了 `tier=advanced`、`reasoning_effort=high`，Smart Route Pool 解析为 `resolved_model:"gemini-app2api/gemini-neon"`、`resolved_tier:"advanced"`，而非 `workbuddy/deepseek-v4.1-flash`（standard）。4 名队友首轮全部因该模型配额 429 / provider cooldown 失败。改派 `workbuddy/deepseek-v4.1-flash`（`tier=standard`）后 4 名新队友均进入 `running`（D 后因 SSE 解码失败终止，见 §一.6）。
- **问题**：只读审查/巡检类任务按池指南（architecture/planning/hard debugging → advanced；guided coding/tests → standard）应 standard 起步；本次用 advanced 属过度配置，撞上高阶模型更紧的配额窗口，直接造成 4 路审查空转。仓内审查默认模型亦为 `deepseek-v4.1-flash`（`docs/handoff/2026-12-14-ponycli-headless-review-handoff.md:40,76`、`scripts/audit/replay.sh:25`）。
- **修复建议**：`spawn_teammate` 审查/巡检类默认 `standard`（deepseek-v4.1-flash），显式升级需理由；高阶 provider 处于 cooldown 时自动降级到 standard；记录 `resolved_model` 便于 429 归因。现有工具面**没有更改已有队友模型的 API**（`send_message` / `interrupt_agent` / `spawn_teammate` 均只能新建），本次已按用户要求重新以 deepseek 模型派出 4 名新队友接续。
- **验证**：spawn 回执 `resolved_model=workbuddy/deepseek-v4.1-flash, resolved_tier=standard`；新队友不再报 429。

---

## 二、代码级风险与建议（P2，不阻断）

> 标注【A】/【B】为队友 A/B 报出并经 Lead 复核或采信（附位置证据）；未标为 Lead 实查。

1. **`docs/contracts/env-vars.json` 未随 Wave 4a 更新**：方案 §4 Wave 4a 验收写明「同提交更新 `docs/contracts/env-vars.json` 与 `docs/observability.yaml`」，实际 diff 为空；`env-registry` exit 0（无未登记新增 env）。若确认 N/A 应在 PR 描述/方案记录「无 env 变更」，避免验收条款静默缺失。
2. **ADR 状态仍为 proposed**：`.agents/notes/proposed/architecture/2026-12-16-ponycli-composable-capability-refactoring-plan.md:3` 为 `Status: proposed`，而 Wave 1a–5 已在本 PR 落地（Wave 4b 延后）。按 `write-adr` 规则「多阶段提案部分落地：落地部分拆条记 implemented，未落地部分留 proposed」，建议拆条/迁移；当前 `adr:check` exit 0 只保证形状。
3. **ACP 父策略交集对 Edit 不对称**：`crates/pony-agent-core/src/agent/tools_orchestration.rs:1028-1045` 的 `fs_write_allowed` 对 `Write` 做 disallowed + allowed-set 交集，对 `Edit` 只查 `is_tool_disallowed` 未查 `is_tool_in_allowed_set`；父 `allowed_tools` 含 Write 不含 Edit 时仍声明 `fs.writeTextFile`。
4. **未知 `tool_authorization_mode` fail-closed 口径不一致**：`path_permission.rs:46-64` 对未知 mode 返回 `false`；`governed_executor::decide_with_policy`（`governed_executor.rs:339-349`）在 `profile=FullAccess` + 未知 mode 时忽略 mode 仍允许外部读。两处安全判定应统一「未知即拒绝」。
5. **`ExecutionBudget.timeout_secs` 未在 core 运行时消费**：`invocation_mode.rs:152` 写入 budget，但 core 无消费者（CLI 自身 `main.rs:790` deadline；子智能体 `request.timeout_ms`）。若仅作数据保留应在契约注释/方案注明；否则接线。
6. **GitReadExtensions 边界**（Lead + B 复核）：`git_read_extensions.rs:409-424` 清了 `GIT_CONFIG_GLOBAL` 但未指向空设备（`~/.gitconfig` 仍被读取；`log.showSignature`+`gpg.program` 可在只读工具中派生执行器，建议 `GIT_CONFIG_GLOBAL=/dev/null`（Windows `NUL`）+ `--no-show-signature`）；未设 `GIT_OPTIONAL_LOCKS=0`（`git status` 可刷新 index）；Windows 下 stdout 超 64KiB 时读线程提前停读关闭管道，子进程可能阻塞写至 15s 超时（截断退化为超时错误）；Windows 平台可执行搜索（PATHEXT）与 workspace_root 缺失回退默认根亦未见显式约束。
7. **【A】扩展工具遥测误标 P2 关联**：`names.rs` 未收录扩展名（已升 §一.4 P1）。
8. **【A】`extension-reserved-name-check-incomplete`**：`capabilities/mod.rs:225-296` 未复用 `contract.rs:633-676` 的 `is_reserved_builtin_alias`；`model_name="Plan"` / `"ask"` / `"tool.foo"` 装配期不拒绝（`Plan`/`ask`/`tool.` 不在快照别名与手写前缀表），违背 plan.md:173 保留别名约束。
9. **【A】`execution-policy-deserialize-symlink-escape-default-true`**：`execution_policy.rs:257-277` 的 `allow_global_skill_symlink_escape` serde 缺省恒 `true`，与 `interaction=non_interactive` 无关；线缆/配置恢复缺字段时静默放宽符号链接逃逸，与「NonInteractive 默认 false」fail-closed 不符，建议改为随 interaction 派生（或最保守缺省 false）。
10. **【A】`narrow-allowed-tools-readdocument-alias-collapse`**：`names.rs:25-70` 的 canonical 表无 `"ReadDocument"`（只有 `workspace_read_document`），`is_product_alias("ReadDocument")=false`、`canonical_key="readdocument"`；父 `allowed_tools=["ReadDocument"]`、子 `["workspace_read_document"]` 求交得 `Some([])` 静默全拒；`snapshot.rs:48-58` 同理。
11. **【A】`recipe-extension-active-primitives-name-inconsistency`**：`turn_prep.rs:861-876,1714-1732` 对扩展工具 primitive 名（`git_read_log`）与模型名（`GitLog`）双名不同源：`--allowed-tools GitLog` 会丢 primitive 后以模型名回填；`--allowed-tools git_read_log` 又会在定义过滤时误杀，`TurnCapabilitySnapshot.active_primitives` 的「primitive 集合」契约不成立。
12. **【A】`policy-hooks-not-implemented-by-modules`**：`rg "impl .*PolicyHook for"` 仅命中测试（`wave2_capabilities_and_recipes_contract.rs:375,390`）；`FsReadModule`/`PlanModeModule` 未提供方案承诺的 `PathGuardHook`/`PlanModeWriteHook`，门禁仍硬编码在 `governed_executor.rs:445-487`；`deferred_primitives`/`composite_primitives` 无消费点（仅 Phase 2 承诺未落地，建议标 N/A 或补实现）。
13. **【A】`ask-branch-precedes-tool-rule-deny`**：`governed_executor.rs:422-443` 第 6 步 Ask 命中即返回 `WaitingHost`，先于第 7 步 `ToolRule::Deny`；交互模式下显式 Deny 规则被绕过（NonInteractive 会折叠为 Deny，但语义仍是 Deny 规则失效）。属存量，但方案 Stage-1 声明 Deny 优先级，建议同修。
14. **【A】`interactive-acp-permission-handle-dropped`**：`runtime/mod.rs:603-626 → tool_runtime.rs:76-99 → governed_executor.rs:832-841 → tools_orchestration.rs:236-243`：`acp_permission` 从未进入 `PrimitiveToolHandlerRequest`（`tools/exec.rs:62` 有字段但桥接未传），交互式 `acp_delegate` 实际恒走 `FailClosedPermissionHandler`；新增 `host_control_available` 分支在正常治理链空转（fail-closed，非提权，但交互功能失灵）。
15. **【A·待复核】`serve-recipe-policy-ceiling-downgrades-full-access`**：`serve_cli.rs:176-178` / `acp_server.rs:1080-1083` 注入 `interactive_full` 的 `WorkspaceWrite` base_policy 成为硬上限（`runtime/mod.rs:588-592` 只 narrow）；当前调用点传 `None` 未触发，若后续 serve 支持 `--permission-mode full-access` 会被静默降级。
16. **【B】`hotloader-skill-scan-hardcodes-global-symlink-escape`**：`workspace_hotloader.rs:1097-1120,1169` 的 `let allow_symlink_escape = scope == AgentScope::Global;` 硬编码，扫描侧无策略入参；本 PR 只把 `allow_global_skill_symlink_escape` 穿透到正文加载侧（`skill_body.rs:97-118`、`tools/misc.rs:548-559`），非交互收紧 false 时扫描仍跟随全局根符号链接读取 frontmatter 并进清单，扫描/加载口径分裂且有根外元数据泄露。
17. **【B】`acp-cli-host-handlers-bypass-execution-policy`**：`crates/pony-acp/src/session.rs:115-134,607-634` 的 `cli_capability_handlers` 用默认 `WorkspaceFsHandler::new`（`allow_write:true`、符号链接逃逸默认 `true`）并凭 hint 挂终端 handler，`ponycli acp` 非交互一次性调用不经 `ExecutionPolicy`/`--permission-mode` 交集，与 `acp_delegate` 的 `intersect_acp_capabilities_detailed` 口径不一致。
18. **【A/B】其它待复核线索**：`document/image` 双解析宽松复核（`document_conversion.rs:191-224`、`image_artifact.rs` 先严格再宽复核，仅浪费但 TOCTOU 双解析）、`ToolSearch` MCP 字符串嗅探、`recipe-extension` `intern_static_str` 进程级泄漏（同名字符串一次性，量级可控）。
19. **死代码/注释**：`skill_invocation.rs:514` 的 `#[allow(dead_code)] build_turn_injection` 与 `subagent_runtime.rs:1345` 的 `#[allow(dead_code)] SubagentWorkerSpec` 等与 clippy `allow_attributes_without_reason` 增长同源；`wave61_team_activation.rs:746` 注释仍写旧函数名（断言已迁到 `_with_snapshot`，生产路径仅新函数，不算弱化）。

---

## 三、已核查通过的关键验收点（Lead 实查 + 测试实跑）

- **Recipe 矩阵**：5 配方 × 15 模块与方案 §3.3.1 逐项一致（`recipes.rs:96-140`）；`AgentAssembler` 先取全量 47 项冻结快照定 winner、再按挂载集合过滤（`capabilities/mod.rs:210-262`），`from_descriptors` + `snapshot_id=recipe:<id>@v1`；跨模块重复 primitive 装配期 `Err`。
- **两段式策略**：Stage-1 无 Allow 提前短路（`governed_executor.rs:321-560`）；Stage-2 `fold_non_interactive` 将 `ApprovalRequired`/`WaitingHost` 折叠为 `Deny`（`:642-663`）；`FailClosedPermissionHandler` 测试通过（注：§二.13 的 Ask 先于 Deny 规则为另一问题）。
- **`host_control_available` 去硬编码**：`runtime/mod.rs:598-600` 由 `effective_policy.is_interactive()` 派生；仓内非测试代码仅 `dispatcher.rs:110-121` 默认值保留 `true`（`execution_policy` 为 NonInteractive 时 `||` 仍判非交互）。
- **轮初快照与 KV 前缀**：`TurnCapabilitySnapshot` 轮初冻结（`turn_prep.rs:946-953`），主对话 + Prefix-Fork compaction 共用同一快照；`wave3_headless_readonly_main_turn_and_prefix_fork_compaction_are_byte_identical` 通过；`context.rs` 2946 行 / `context_compaction_prefix.rs` 175 行，`size:check` 0 新违规。
- **Git 只读扩展**：无 shell 直调、禁危险 flag、禁 `-` 前缀 ref/path、`--` 隔离路径、清 `GIT_*` 环境、15s 超时、64KiB 截断测试通过（边界加固见 §二.6）。
- **三档 `--permission-mode` 与模式映射**：与方案 §3.4 一致（`invocation_mode.rs:98-180`、`wave4a` 测试）；REPL 收口排除 `AskUser`/`PlanMode`/`AcpDelegate`。
- **子会话单调收紧**：`derive_child_execution_policy` 无条件 `parent.narrow(&child)`（`subagent_runtime.rs:2859-2923`）；ReadOnly 强制 `readonly_auditor`；ACP `capabilities_hint` 与父策略求交；写域受限禁 `job_start`。
- **门禁通过项**：`version:check`、`adr:check`、`size:check`、`check-crate-layering.mjs`、`contract:check`、`check-env-registry.mjs`、`GATE_BASE=origin/main node scripts/observability/gate.mjs`、CI `release-check` / `verify-frontend` / `Redline Path Check` 均 PASS。
- **新增契约测试实跑全绿（5 组 28 个）**：`wave1b_invocation_mode_contract`（3）、`wave4a_recipes_and_cli_flags_contract`（4）、`wave1a_non_interactive_policy_contract`（5）、`wave2_capabilities_and_recipes_contract`（10）、`pony-agent-core --lib wave3_capability_snapshot`（6）；队友 A/B 另跑 `pony-protocol --lib execution_policy`（5）、`pony-tools --lib path_permission`（27）、`governed_executor`（19）、`capabilities::`（3）全绿；D 侧已跑 `runtime_suite c9_policy_gate_evaluated_once`、`acp_suite g2_connect_with_capabilities` 等（无最终报告）。

---

## 四、验证台账（命令 → 退出码 → 结论）

| 命令 | 退出码 | 结论 |
| :-- | :--: | :-- |
| `npm run version:check` | 0 | 版本四处同步 PASS |
| `npm run adr:check` | 0 | ADR 形状/归档校验 PASS（状态语义见 §二.2） |
| `npm run size:check` | 0 | 0 new violation / 54 grandfathered |
| `node scripts/check-crate-layering.mjs` | 0 | 11 member 0 新增跨层违规 |
| `npm run contract:check` | 0 | TS/Rust 字段无漂移 |
| `node scripts/check-env-registry.mjs` | 0 | 110 变量 / 111 登记 / 0 未登记新增 |
| `bash .meta/gates/backlog-gate.sh` | **1** | 3 项违规（缺 owner / touched_paths / 租约） |
| `npm run rust:lint` | **1** | 新增/恶化 54 键 clippy 基线增长 |
| `GATE_BASE=origin/main node scripts/observability/gate.mjs` | 0 | 3 收口点 / 71 文件，通过 |
| `cargo-lane.sh test -p pony-cli --test wave1b_invocation_mode_contract` | 0 | 3 passed |
| `cargo-lane.sh test -p pony-cli --test wave4a_recipes_and_cli_flags_contract` | 0 | 4 passed |
| `cargo-lane.sh test -p pony-tools --test wave1a_non_interactive_policy_contract` | 0 | 5 passed |
| `cargo-lane.sh test -p pony-agent-core --test wave2_capabilities_and_recipes_contract` | 0 | 10 passed |
| `cargo-lane.sh test -p pony-agent-core --lib wave3_capability_snapshot` | 0 | 6 passed（648 filtered） |
| CI run `49954624957`（governance） | **failure** | backlog-gate FAIL |
| CI run `49954624944`（verify-linux / verify-win） | **failure** | clippy-baseline FAIL（两侧） |
| CI run `49954624944`（verify 聚合） | **failure** | fail-closed 真值矩阵 FAIL |
| `gh pr view 306 --json mergeStateStatus` | 0 | `BLOCKED` |

---

## 五、Agent Team 四路执行台账（如实记录）

| 路线 | 队友 / 模型 | 结果 |
| :-- | :-- | :-- |
| A 策略契约与配方/CLI（第 1 轮） | `policy-contract`（gemini-neon，advanced） | 首轮 provider cooldown 429 失败，显示 `inactive`、无 `last_error` |
| B 工具安全与权限（第 1 轮） | `tools-security`（gemini-neon，advanced） | 同上 |
| C 运行时与回归（第 1 轮） | `runtime-core`（gemini-neon，advanced） | HTTP 429 `NATIVE_QUOTA_INSUFFICIENT`，显示 `inactive` |
| D 验证与治理（第 1 轮） | `verification-governance`（gemini-neon，advanced） | provider cooldown 429，显示 `inactive` |
| A 重派 | `a-policy-ds`（deepseek-v4.1-flash，standard） | **已完成完整审查**：无 P0；报出 P1 `extension-telemetry-mislabeled-as-run` + 6 项 P2（reserved names、serde symlink escape 默认 true、ReadDocument 别名坍缩、active_primitives 双名、PolicyHook 未实现、Ask 先于 Deny）+ 过程问题根因定位（`subagent_runtime.rs:1037-1052`）；因 team 工具不可用无法 claim/send_message，最终报告由 Lead 从收件箱与会话日志核取 |
| B 重派 | `b-security-ds`（deepseek-v4.1-flash，standard） | **已完成完整审查**：报出 P1 `synthetic-dispatch-context-drops-turn-authority` + 4 项 P2（hotloader 符号链接扫描硬编码、git 全局配置未隔离、acp-cli handler 绕过策略、其它边界线索）；同样因 team 工具不可用无法 claim/send_message |
| C 重派 | `c-runtime-ds`（deepseek-v4.1-flash，standard） | 运行至第 227 步仍在核查（正在查 `goal_action_unauthorized` 测试覆盖），经 Lead `interrupt_agent` 收口时无最终报告；其会话日志无 node 收口 |
| D 重派 | `d-verify-ds`（deepseek-v4.1-flash，standard） | 169061ms 后 SSE 解码失败，仅产出「中断轮次检查点」（25k 字符，列出已跑命令/门禁，无最终结论）；`list_agents` 显示 `inactive`、结算通知写「已完成」 |

> 说明：第一轮四路全部因高阶模型配额 429 静默失败（催生 §一.6 / §一.8）；第二轮 A/B 实际完成实质审查但被「team 工具不可用」（§一.7）与失败状态上报缺陷（§一.6）拖住，D 因 SSE 解码失败无最终报告，C 在核查中被收口。本报告的阻断结论以 Lead 实查命令、CI 日志与 diff 为证据，A/B 发现均已由 Lead 定点复核代码后采信；未复核项显式标注「待复核」。

---

## 六、建议处置顺序

1. 先修 CI 红：clippy 54 键 + backlog 记录字段（`npm run rust:lint`、`bash .meta/gates/backlog-gate.sh` 变绿，CI verify-linux/verify-win/governance/verify 全绿）。
2. 修代码 P1：遥测四站改 `product_visible_tool_name`；`RouterPrimitiveHandler` 透传 `turn_kind`（连带 `acp_permission`）；补负样本测试。
3. 修过程工具：`phase=="failed"` 必须落 `failed + last_error`（§一.6 根因）；队友工具面注册 team 工具；审查类默认 standard 模型 + cooldown 自动降级。
4. 安全加固（P2）：GitReadExtensions `GIT_CONFIG_GLOBAL=/dev/null` + `--no-show-signature` + `GIT_OPTIONAL_LOCKS=0`；ACP Edit allowed-set 对称；未知 mode 统一 fail-closed；hotloader 扫描侧接受策略参数。
5. 治理/文档：补 `docs/contracts/env-vars.json` N/A 说明或登记；ADR 状态按「部分落地」规则拆条/迁移；同步 C9 注释与死代码 allow。
6. 全绿后按红线路径规则由人工确认合并（本 PR 命中 `governed_executor.rs`、`path_permission.rs`），不依赖自动合并。
