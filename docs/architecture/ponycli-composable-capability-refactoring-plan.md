# Pony Agent 组合式能力装配与零阻断 CLI 增量重构方案

- **状态**：Proposed（已完成双路对抗自审与三轮外部实查审阅 `docs/audit/ponycli-capability-plan-review-2026-12-16.md`，第三轮判定**通过可实施**，并已补齐 M1–M3 及全部 P2 细节；待人工批准开工，落地以各 Wave 机械门禁为准）
- **日期**：2026-12-16
- **目标范围**：`pony-protocol`、`pony-tools`、`pony-agent-core`、`pony-cli`、`pony-tui`、`src-tauri`、`scripts/pr-review.mjs`
- **关联文档**：拟议 ADR [`2026-12-16-ponycli-composable-capability-refactoring-plan.md`](../../.agents/notes/proposed/architecture/2026-12-16-ponycli-composable-capability-refactoring-plan.md) · 审阅记录 [`ponycli-capability-plan-review-2026-12-16.md`](../audit/ponycli-capability-plan-review-2026-12-16.md)
- **关联痛点**：`ponycli` 接入 Pony Agent Review 后仍可能被中间审批/交互阻断；现有工具装配呈“全量预装 + 运行期黑名单减法”形态，违背高内聚低耦合原则，造成无头场景 Token 浪费、契约漂移、子智能体权限逃逸与多处维护成本。

---

## 1. 背景与根因诊断（基于当前代码事实）

当前仓库中，决定“一个 Agent 能看到什么工具、提示词怎么说、调用时能否挂起审批”的逻辑被横向切裂为 6 处互不感知的机制：

1. **全量工具注册与全局缓存单例**
   - `crates/pony-tools/src/governed_executor.rs:769` 在 `build_governed_executor_with_hooks` 中无条件加载全量 `ToolRegistrySnapshot::builtin()`（真值源在 `crates/pony-protocol/src/tool_contract/contract.rs:267-271, 529`，当前共 **47 项**内建 primitive），全量注册 `ask_user`、`plan_control`、`workspace_write_file`/`workspace_edit_file`/`workspace_run_command` 等所有 Handler。
   - `crates/pony-tools/src/mcp_config.rs:1215` 的 `surface_tool_definitions()` 基于进程级全局缓存返回 `builtin_tools() + MCP`，而非按当前 Agent 实例装配的能力面动态生成。
2. **宿主交互能力硬编码为 `true`（Review 阻断核心成因）**
   - `crates/pony-tools/src/dispatcher.rs:1677` 已预留 `!context.host_control_available` 守卫，但 `crates/pony-agent-core/src/agent/runtime/mod.rs:534`（及 `crates/pony-tui/src/tui/runtime_bridge/bootstrap.rs:183`）硬编码 `host_control_available: true`。
   - `dispatcher.rs:1838-1889` 对 `TOOL_PLAN_CONTROL`（`ExitPlanMode`）在 `Allow` 分支执行后检查 `is_plan_control_host` 并独立触发 `persist_plan_review_request`（当 `host_control_available == false` 时跳过挂起，handler `exit_plan_mode.rs:62-70` 自身返回 `Ok({ awaitingReview: true, approved: false })` 会误导模型）；`runtime/mod.rs:541-547` 对 `acp_delegate` 注入的 `DispatcherPermissionHandler` 会直接写 `PendingControlRequest` 轮询至超时。
3. **Model Surface、`CapabilityRegistry`、`LocalTurnPlanner` 与 Policy Gate 各自为政**
   - `turn_prep.rs:302` 的 `resolve_tool_surface_and_skills` 仅感知 `ToolSurfacePolicy` 与 `HarnessMode`，而 `ToolSearch` / `mcp_resource_read`（`tool_exec.rs:344-363, 541-600`）与 `planner_skills`（`turn_prep.rs:324-340`）直接查全量 `CapabilityRegistry`；`LocalTurnPlanner`（`planner.rs:84-89, 243-320`）直接查全局 `builtin_tool_surface()` 本地合成工具调用。
4. **子智能体 / 队友 / `workflow` / `acp_delegate` 派生链未继承父级权限边界（Review 阻断与提权成因）**
   - `subagent_runtime.rs:1541` 硬编码 `tool_authorization_mode: None`；`orchestration.rs:2838-2860` 的队友驱动将 `parent_session_id` / `role_preset` / 预算全部置空；`tools_orchestration.rs:315-342` 的 `execute_workflow` 未接 `ToolExecutionContext`。
   - `tools_orchestration.rs:213-228` 的 `execute_acp_delegate` 虽受 `spec.capabilities_hint.{fs,terminal}` 门控（默认 `false`，`pony-acp/src/client.rs:364` 遵循 `caps = hint ∧ handler`），但 `capabilities_hint` 来自启动期静态 spec、**未与父会话 `ExecutionPolicy` 求交收紧**，因此只读/无头父会话仍可能委派具备写/执行 hint 的 ACP 代理。
5. **提示词渲染未与实例装配面联动**
   - `crates/pony-tools/src/tools/prompt_contract.rs:190-216` 仅对 4 条 `{{guideline:<key>}}` 按 `visible()` 删行，对 `{{tool:<primitive>}}`（如 `system_prompt_template.rs:30` 的 `{{tool:skill_load}}`、`TEAM_POLICY_TEMPLATE` 及 `workspace_hotloader.rs:1683` 的 `CATALOG_HEADER_TEMPLATE`）直接走 `resolve_model_name`（查不到即 `panic!`，`prompt_contract.rs:245-253`），且 `PendingHeader`（`prompt_contract.rs:179-183`）仅识别 `- ...:`，无法清理无冒号的顶层悬空段落标题。
   - `context.rs:455-464, 650-660` 与 `compaction_ops.rs:50`（`CompactionPrefixContext`）仍读全局 `OnceLock` 缓存 `base_system_prompt()`，未与实例级装配结果绑定。
6. **CLI 入口层健壮性缺陷（面向通用自动化/脚本场景；与当前 `pr-review.mjs` 阻塞无直接因果）**
   - 注：`scripts/pr-review.mjs:421-446, 739` 已固定传 `--timeout-secs` 且使用 `stdio: ["ignore", stdoutFd, stderrFd]`，不会命中以下两条；但在通用 CI/PTY 脚本与本地 REPL 中属于真实健壮性缺陷：
   - `crates/pony-cli/src/main.rs:253` 在 `text` + TTY 且未传 `--timeout-secs` 时会读 stdin 交互选 provider，即使已传 `-p` 或处于带 PTY 的自动化脚本环境也会卡死；
   - `crates/pony-cli/src/main.rs:2505` 无条件调用 `read_stdin_if_piped()`，当上游进程传 `-p` 且 stdin 为未关闭 EOF 的 pipe 时会永久阻塞；
   - `crates/pony-cli/src/main.rs:2554-2616` 的本地 `ponycli` REPL 无审批/作答与 `graph_resume_ask` 续轮 UI，不能直接分配 `HostInteraction::Interactive`。

---

## 2. 架构目标与核心不变量

借鉴 DeepSeek Harness（DSH）的**空内核 + 垂直能力包 + 组合根做加法装配**思想，结合 Rust 静态类型、Workspace 分层与既有门禁约束，确立 7 条不可违背的架构不变量：

1. **静态边界装配期消灭（Zero-Load Principle）**：由 Agent 形态与启动参数静态决定的禁用能力（如无头下的 `ask_user` / `echo_input` / `plan_control`、只读下的 `workspace_write_file` / `workspace_edit_file` / `workspace_run_command` / `todo_write` / `acp_delegate`、无头未预授权的审批型 MCP 工具），**在装配期根本不加载**——不进实例级 `ToolRegistrySnapshot`、不进发给模型的 `ToolDefinition`（Wave 3 切换）、不进 `CapabilityRegistry` 可见面与 `LocalTurnPlanner`、不进实例级 System Prompt、不注册 Handler。0 Token 浪费、0 额外轮次。
2. **先全量定胜者、后子集裁剪（Anti-Winner-Drift Invariant）**：`ToolRegistrySnapshot::from_builtin_definitions` 会按传入集合重算多对一产品名胜者与 `ToolExposure`（`contract.rs:271-311`），若直接向其传子集会导致被裁产品名静默漂移到低优先级 primitive（如不挂 `workspace_run_command` 时 `time_now` 顶替产品名 `Run`）。因此装配算法**必须先从全量 47 项 `ToolRegistrySnapshot::builtin()` 定好 winner / exposure / 槽位序，再按挂载集合过滤 descriptors 并经 `ToolRegistrySnapshot::from_descriptors(snapshot_id, ...)` 构造实例快照**，同时在装配期校验跨模块 primitive 唯一性（防重复注册）。
3. **动态边界策略注入 + 单调求交门禁（Monotonic Gate Intersection）**：仅对已加载工具的**参数相关动态边界**（如 `workspace_read_file` 越界读路径、`ToolRule::Ask`）保留运行期守卫；Stage-1 所有规则采用**单调收紧求交**（绝不允许白名单提前短路绕过只读/路径/Plan/Deny 门禁），Stage-2 在 `PolicyEngine::evaluate_with_context` **返回前**（早于 `child_dispatch.rs:175` preflight）将 `NonInteractive` 下的 `ApprovalRequired | WaitingHost` 折叠为 `PermissionVerdict::Deny`（单子项失败不影响 `workspace_batch` 同批合法只读子项）。
4. **Crate 分层零倒挂与存储/线缆兼容不变量**：
   - 严格保持 `pony-protocol` → `pony-tools` → `pony-agent-core` → `pony-cli`/`pony-tui`/`src-tauri` 单向依赖，绝不让 `pony-protocol` 反向依赖 `pony-tools`；
   - 保持 `pony-protocol::tool_contract::{builtin_tools, ToolRegistrySnapshot::builtin}` 为 47 项内建 Schema 目录真源（满足 `contract_view_tests.rs:189`、TS1–TS3 与 `tool_surface_singularity.rs` Golden Hash），且**保持 `pony_protocol::tool_contract::TurnToolView`（`contract.rs:734-756`）语义不动**；
   - **存储与线缆回滚不变量**：全程不修改 `crates/pony-storage` 表结构与 `PendingControlRequest` / `cli-sessions.json` 落盘格式；`DispatchContext`（`#[serde(rename_all = "camelCase")]`）任何新增字段必须使用 `#[serde(default, skip_serializing_if = "Option::is_none")]` 并通过 `npm run contract:check`（若触及 TS 契约快照则同提交更新 `src/types/`），确保任意 Wave 可零状态污染 `git revert`。
5. **单调收紧（Monotonic Narrowing）**：宿主在组合根注入基础 `ExecutionPolicy`；子会话、子智能体、队友、`workflow` 与 `acp_delegate` 强制执行 `parent_policy.narrow(&child_policy)`（含 `acp_delegate` 的 `capabilities_hint` 与父 policy 求交），只可收紧，绝不可放宽。
6. **KV Cache 前缀稳定与既有门禁零破坏**：
   - `prepare_turn` 与 Prefix-Fork 压缩（`compaction_ops.rs:50`）共享同一份轮初冻结的 **`TurnCapabilitySnapshot`**（避免撞名 `TurnToolView`），保证主对话与压缩分叉点逐字节一致；
   - 保留全局 `base_system_prompt()` 冻结语义（保 PT1–PT6 与 `context.rs:2829` 的 4309 字节断言）；提前拆出 `context.rs` 辅助函数，确保不触碰 `size:check` 的 3000 行红线（`context.rs` 当前 2995 行）；
   - 保留 `CliTurnSink` 对 `turn:suspended` → `ExitCode::PermissionDenied(6)` 的终态映射（保 `headless_contract.rs` 契约测试与最后一道防死循环底线）。
7. **无 Shell 注入只读执行**：严禁对 `sh -lc` / `cmd /C` 使用字符串前缀白名单（如 `Run(git diff*)`）。无头只读模式不挂载通用 `ShellModule`，只按需挂载无 shell 直调（`Command::new("git").args(...)`）且做参数与环境变量清洗的 `GitReadExtensionsModule`。

---

## 3. 目标架构设计（按 Crate 分层）

### 3.1 `pony-protocol`：纯值契约层（零业务逻辑、零反向依赖）

新增 `crates/pony-protocol/src/execution_policy.rs`（纯数据结构与单调求交函数）：

- `HostInteraction`：`Interactive` | `NonInteractive`
- `PermissionProfile`：`ReadOnly` | `WorkspaceWrite` | `FullAccess`
  - **消除与既有 `PermissionMode` 的双轨**：将 `crates/pony-agent-core/src/agent/headless.rs:232-276` 的 `PermissionMode` 迁移为 `pub type PermissionMode = pony_protocol::execution_policy::PermissionProfile;`，保留全部 `FromStr` 别名（`deny` / `read-only` / `read_only` 等）与 `tool_authorization_mode()` 语义，保证 `headless_contract.rs:803-831` 与 `docs/contracts/env-vars.json` 100% 向后兼容；
  - 同步提供 `allows_external_read()` 取代 `governed_executor.rs:482` 等处散落的 `== Some("full_access")` 硬编码；本期不引入边界模糊的 `Bypass` 档位。
- `ToolSpecPattern`：纯值枚举 `ToolName(String)`（不含任何 Shell 语法解析逻辑）
- `ExecutionBudget`：保留两个独立正交的既有上限门（不混为一谈）：
  - `timeout_secs: Option<u64>`
  - `max_tool_hops: Option<usize>`（对应 `limits.rs:261` / `PONY_AGENT_MAX_TOOL_HOPS_PER_TURN`，CLI `--max-tool-hops` 绑定至此）
  - `max_tool_followups: Option<usize>`（对应 `limits.rs:291` / `PONY_AGENT_MAX_TOOL_FOLLOWUPS_PER_TURN`）
  - `max_tokens: Option<u64>`
  - 若 CLI 或配置显式覆写预算，同提交同步更新 `docs/contracts/env-vars.json` 契约说明。
- `ExecutionPolicy`：
  - `interaction: HostInteraction`
  - `profile: PermissionProfile`
  - `allowed_tools: Option<Vec<ToolSpecPattern>>`（`None` = 不限；`Some(...)` = 前置准入交集）
  - `disallowed_tools: Vec<ToolSpecPattern>`（黑名单，最高优先级拒绝）
  - `allow_global_skill_symlink_escape: bool`（桌面交互默认 `true`，`NonInteractive` 默认 `false`）
    - **穿透改动链（M2）**：将 `crates/pony-tools/src/path_permission.rs:413-437` 的 `trusted_skill_roots_with_policy(workspace_root, allow_global_symlink_escape: bool)` 去除 `AgentScope::Global => push_trust_root(..., true)` 硬编码，同提交穿透两处真实调用点（`crates/pony-tools/src/path_permission.rs:501`、`crates/pony-tools/src/skill_body.rs:104`），并同步核对 `crates/pony-tools/src/workspace_hotloader.rs:2197` 注释与技能加载侧口径一致。
  - `budget: ExecutionBudget`
  - 提供纯函数 `ExecutionPolicy::narrow(&self, child: &ExecutionPolicy) -> ExecutionPolicy`：
    - `interaction`：`NonInteractive` 传染；
    - `profile`：取较严档位（`ReadOnly < WorkspaceWrite < FullAccess`）；
    - `disallowed_tools`：取并集；`allowed_tools`：取交集；
    - `allow_global_skill_symlink_escape`：逻辑与（`&&`）；
    - `budget`：四个数值字段各自独立单调取小（有界覆盖 `None`，双有界取 `min`）。
- **保持底层真源不动**：`crates/pony-protocol/src/tool_contract/{contract.rs, schema.rs, tool_ids.rs}` 继续作为 47 项内建工具 Descriptor、优先级、冻结顺序及 `TurnToolView`（授权面）的唯一纯契约真源。

### 3.2 `pony-tools`：垂直能力包、装配器与两段式策略引擎

新增独立目录 `crates/pony-tools/src/capabilities/`（避免膨胀 `governed_executor.rs`）：

1. **`CapabilityModule` 与装配契约（统一命名 `AgentAssembler`，显式区分四类绑定，严守 PA-076 P2-6 禁双执行路径）**
   ```rust
   pub enum ToolBinding {
       /// 标准内建 primitive handler（绑定到 ToolRouter 或专用 handler）
       Primitive { primitive: &'static str, handler: Arc<dyn PrimitiveToolHandler> },
       /// 复合工具（workspace_batch / workspace_gather_context），经 register_composite_handler_with_authority 注册；
       /// 子工具只读权限集由装配器从当前已挂载 active_primitives ∩ READ_ONLY_PRIMITIVES 动态派生，不再使用静态写死切片
       Composite { primitive: &'static str },
       /// 延迟/注册表托管工具：不注册 composite handler；
       /// - TOOL_MCP_RESOURCE_READ 走既有 mcp_resource_read_deferred_handler（tools/mod.rs:256）；
       /// - TOOL_TOOL_SEARCH 走 tool_search_deferred_handler（tools/mod.rs:257）并在 agent-core tool_exec.rs:344 拦截。
       DeferredBuiltIn { primitive: &'static str },
       /// Recipe 专属扩展工具（不进 47 项内建冻结表；须遵守 contract.rs:557-600 的 Dynamic 身份规范）
       RecipeExtension { descriptor: ToolDescriptor, handler: Arc<dyn PrimitiveToolHandler> },
   }

   /// 装配期上下文：透传配方 ID、基础策略与唯一装配器引用
   pub struct AssemblyContext<'a> {
       pub recipe_id: &'static str,
       pub policy: &'a ExecutionPolicy,
       pub assembler: &'a mut AgentAssembler,
   }

   /// 模块随能力注入的运行期策略钩子（如 PathGuardHook、PlanModeWriteHook）
   pub trait PolicyHook: Send + Sync {
       fn evaluate(&self, ctx: &PolicyEvalContext) -> Option<PermissionVerdict>;
   }

   /// 装配器最终产物：实例级快照、模型工具面（定义序）、活跃原语集、Handler 注册表与策略钩子集
   pub struct AssembledCapabilities {
       pub snapshot: ToolRegistrySnapshot,
       pub model_tools: Vec<ToolDefinition>,
       pub active_primitives: BTreeSet<String>,
       pub policy_hooks: Vec<Arc<dyn PolicyHook>>,
   }

   pub trait CapabilityModule: Send + Sync {
       fn id(&self) -> &'static str;
       fn category(&self) -> CapabilityCategory;
       fn register(&self, ctx: &mut AssemblyContext<'_>);
       fn policy_hooks(&self, _policy: &ExecutionPolicy) -> Vec<Arc<dyn PolicyHook>> { Vec::new() }
   }
   ```
2. **垂直能力包清单（统一使用 `TOOL_*` 常量名 + 模型可见名；`interactive_full` 覆盖全部 47 项内建 primitive 无重叠）**
   - 位于 `pony-tools/src/capabilities/`：

   | 模块 | 包含 primitive（`tool_ids.rs` 常量） | 模型可见名 / 说明 |
   | :--- | :--- | :--- |
   | `FsReadModule` | `TOOL_WORKSPACE_READ_FILE`, `TOOL_WORKSPACE_READ_FILE_SEGMENT`, `TOOL_WORKSPACE_GATHER_CONTEXT`, `TOOL_WORKSPACE_LIST_FILES`, `TOOL_WORKSPACE_PATH_INFO`, `TOOL_WORKSPACE_SEARCH_TEXT`, `TOOL_WORKSPACE_GLOB_FILES`, `TOOL_FUZZY_FILE_SEARCH`, `TOOL_WORKSPACE_READ_DOCUMENT`, `TOOL_VIEW_IMAGE`, `TOOL_SPILL_READ`, `TOOL_WORKSPACE_BATCH` | `Read`, `List`, `Search`, `Glob`, `FuzzySearch`, `ReadDocument`, `ViewImage`, `SpillRead`, `Batch`（含 `PathGuardHook`，透传 `allow_global_skill_symlink_escape`；复合工具子权限集按已挂载 `active_primitives ∩ READ_ONLY_PRIMITIVES` 动态派生） |
   | `FsWriteModule` | `TOOL_WORKSPACE_WRITE_FILE`, `TOOL_WORKSPACE_EDIT_FILE` | `Write`, `Edit` |
   | `GitReadModule` | `TOOL_GIT_DIFF_REMOTE` | `GitDiff`（纯内建远端 diff 原语） |
   | `GitReadExtensionsModule` | 无内建 primitive（仅通过 `ToolBinding::RecipeExtension` 注册只读子命令 `log`/`show`/`status`/`rev-parse`/`merge-base`） | 独立拆出以对齐模块级纯挂载粒度（M3）；仅在 `headless_readonly` / `readonly_auditor` 挂载；无 shell 直调 `Command::new("git").args(...)`，封禁 `--output`/`--ext-diff`/`-c`/`--exec-path`/`--git-dir`/`--work-tree`，拒绝 `-` 前缀 ref 并在路径前插 `--`，清理 `GIT_EXTERNAL_DIFF`/`GIT_PAGER`/`GIT_CONFIG_PARAMETERS`/`GIT_CONFIG_COUNT` |
   | `ShellModule` | `TOOL_WORKSPACE_RUN_COMMAND`, `TOOL_JOB_START`, `TOOL_JOB_OUTPUT`, `TOOL_JOB_KILL`, `TOOL_JOB_LIST` | `Run`, `JobStart`, `JobOutput`, `JobKill`, `JobList`（含沙箱与破坏性命令守卫） |
   | `AskUserModule` | `TOOL_ASK_USER`, `TOOL_ECHO_INPUT` | 产品名 `Ask`（主胜者 `ask_user`；仅 `Interactive` 宿主挂载） |
   | `PlanModeModule` | `TOOL_PLAN_CONTROL` | `ExitPlanMode` + Plan 写门禁钩子（仅 `Interactive` 宿主挂载） |
   | `GoalModule` | `TOOL_CREATE_GOAL`, `TOOL_GET_GOAL`, `TOOL_UPDATE_GOAL` | `CreateGoal`, `GetGoal`, `UpdateGoal`（只读模式下允许作为审查锚点） |
   | `TodoModule` | `TOOL_TODO_WRITE`, `TOOL_TODO_LIST` | `TodoWrite`, `TodoList`（因 `TOOL_TODO_WRITE` 为 `ToolKind::Write`（`names.rs:379`），独立拆分后在 `ReadOnly` 配方中物理不挂载，严守 Zero-Load 原则） |
   | `WebModule` | `TOOL_WEB_FETCH_URL`, `TOOL_WEB_SEARCH_QUERY` | `WebFetch`, `WebSearch` |
   | `CoreUtilityModule` | `TOOL_TIME_NOW`, `TOOL_PRESENT`, `TOOL_SKILL_LOAD`, `TOOL_MCP_RESOURCE_READ`, `TOOL_TOOL_SEARCH` | `TimeNow`（Internal，非 `Run` 胜者）, `Present`, `SkillLoad`, `McpResourceRead`, `ToolSearch` |
   | `McpOverlayModule` | 无内建 primitive（投影期外部工具过滤器） | 复用进程级全局 MCP 通道（`mcp_config.rs:1209-1215`），按 `AssemblyContext.policy` 在实例投影期过滤外部工具（`NonInteractive` 下跳过未预授权且 `requires_approval == true` 的工具；`ReadOnly` 下仅投影只读 MCP 工具） |

   - 位于 `pony-agent-core/src/agent/capabilities/`（消除对 `pony-acp` / `pony-agent-core` 反向依赖）：

   | 模块 | 包含 primitive（`tool_ids.rs` 常量） | 说明 |
   | :--- | :--- | :--- |
   | `ReadOnlySubagentModule` | `TOOL_SUBAGENT` | 强制经 `narrow()` 锁定为 `ReadOnly + NonInteractive`，专供 `headless_readonly` / `pr-review.mjs:459` 并行复核；与 `FullTeamOrchestrationModule` 互斥 |
   | `FullTeamOrchestrationModule` | `TOOL_SUBAGENT`, `TOOL_WORKFLOW`, `TOOL_SPAWN_TEAMMATE`, `TOOL_LIST_AGENTS`, `TOOL_SEND_MESSAGE`, `TOOL_INTERRUPT_AGENT`, `TOOL_DRAIN_INBOX`, `TOOL_TEAM_TASK_CREATE`, `TOOL_TEAM_TASK_UPDATE`, `TOOL_TEAM_TASK_LIST`, `TOOL_TEAM_TASK_GET` | 11 项编排原语（不含 `TOOL_ACP_DELEGATE`）；所有派生链强制 `parent_policy.narrow(&child_policy)` |
   | `AcpDelegateModule` | `TOOL_ACP_DELEGATE` | 独立拆出以对齐模块级挂载粒度；仅 `interactive_full` 默认挂载；`NonInteractive` 下为 `runtime/mod.rs:541-547` 注入 `FailClosedPermissionHandler`；`capabilities_hint.{fs,terminal}` 强制与父 `ExecutionPolicy` 求交 |

3. **`AgentAssembler` 装配算法与 `AssembledCapabilities`（修复 H1、N1、N5、N7、M3 + MCP 全局通道边界）**
   - **Step 1（全量定胜者，绝不重算）**：读取全量 47 项 `full_snapshot = ToolRegistrySnapshot::builtin()`（保留每个 primitive 的权威 `model_name`、`exposure` 与 `slot` 顺序），同时保留 `builtin_tools()` 的定义序用于生成模型工具面 `Vec<ToolDefinition>`。
   - **Step 2（跨模块唯一性校验 + 集合裁剪）**：
     - 收集所有挂载模块声明的内建 primitive 集合，**在装配期强制校验跨模块无重复 primitive**（防止同时挂载 `ReadOnlySubagent` 与 `FullTeamOrchestration` 触发 `contract.rs:378-383` 的 `"tool registry contains duplicate descriptor id"` 硬错）；
     - 仅保留挂载集合对应的 descriptors（保持原槽位相对顺序），**绝不再调 `from_builtin_definitions(subset)`**，从根源杜绝 `time_now` 顶替 `Run` 等产品名静默漂移；
     - 为 `ToolBinding::Composite`（`workspace_batch` / `workspace_gather_context`）按 `active_primitives ∩ READ_ONLY_PRIMITIVES`（`governed_executor.rs:56-64`）动态派生复合子权限集并传给 `register_composite_handler_with_authority`。
   - **Step 3（扩展工具身份规范、遥测防误标与快照 ID）**：每个 `RecipeExtension` 必须符合 `contract.rs:557-600`（`validate_descriptor_identity`）规范：
     - `source = ToolDescriptorSource::Dynamic`
     - `descriptor_id = "dynamic:git_read:<subcmd>"`（如 `"dynamic:git_read:log"`）
     - `handler_provenance.source_id = "recipe-extension:git-read"`（显式非 `"builtin-tools"`）
     - `model_name`（如 `"GitLog"`）在装配期校验不与 47 项内建产品名、内部 canonical 名及保留别名（`is_reserved_builtin_alias`，`contract.rs:633`）冲突；
     - **遥测命名防误标**：扩展工具不污染 `model_visible_tool_name_opt`（内建专用表，`names.rs:264-266`），遥测/trace 展示侧统一调用 `product_visible_tool_name(name)`（`names.rs:339`，未知动态名原样透传）或 `descriptor.model_name`，严禁走遗留 `model_visible_tool_name(name)`（避免 `names.rs:334` 的 `.unwrap_or("Run")` 误记为 `Run`）；
     - 按 `(source_id, model_name)` 追加于过滤后的 descriptors 尾部，使用 `ToolRegistrySnapshot::from_descriptors(format!("recipe:{}@v1", recipe.id), descriptors)` 生成实例级快照；配套由 `TurnToolView::from_registry(&snapshot)` 派生既有授权面（不改动 `TurnToolView` 结构体本身）。
   - **Step 4（`McpOverlayModule` 投影期过滤，保留进程级全局通道）**：`install_mcp_tool_channel`（`mcp_config.rs:1209-1215`）继续作为进程级共享单例供多实例（TUI + subagent + teammate）复用；**过滤发生在每个实例的投影期而非安装期**。`HostControlPlane::load_mcp_sources`（`capability_commands.rs:113-128`）更新全局通道后，各实例的 `McpOverlayModule` 按自身 `ExecutionPolicy` 投影外部工具（`NonInteractive` 下跳过未预授权且 `requires_approval == true` 的工具），通过 `swap_tool_surface` 原子刷新实例视图。
   - **Step 5（轮初冻结 `TurnCapabilitySnapshot`）**：`prepare_turn` 轮初一次性冻结不可变 `TurnCapabilitySnapshot`（新命名，不与 `pony_protocol::tool_contract::TurnToolView` 冲突），内含 `model_tools`（定义序）、`active_primitives`、`tool_surface_is_dynamic`、`rendered_base_prompt: Arc<str>`、`rendered_team_policy: Option<Arc<str>>`，同时透传给主对话与 Prefix-Fork `CompactionPrefixContext`。

4. **两段式 `PolicyEngine`（单调求交 + 返回前归约）**
   - **Stage-1（单调求交，无提前短路 Allow）**：
     1. `disallowed_tools` 命中 ⇒ `Deny`；
     2. `allowed_tools` 为 `Some(...)` 且**未命中** ⇒ `Deny`（命中后继续向下检查）；
     3. `PermissionProfile` 门禁（`ReadOnly` 按 `ToolKind` + `ToolPermissionScope` 拦截所有写/执行工具）⇒ 不符即 `Deny`；
     4. `app_settings::ToolRule::Deny` ⇒ `Deny`；
     5. 模块自带 `PolicyHook`（`PlanMode` 写门禁、`PathGuardHook`）⇒ 命中返回 `Deny` / `ApprovalRequired`；
     6. `NonInteractive` 下显式拦截 `TOOL_PLAN_CONTROL`（防止 Wave 1 期间 `ExitPlanMode` 在 `Allow` 分支返回误导性 `awaitingReview: true`）⇒ `Deny`；
     7. 外部 `requires_approval` / `ToolRule::Ask` ⇒ 未获会话授权且未在预授权列表中时返回 `ApprovalRequired`。
   - **Stage-2（唯一出口归约器，置于 `evaluate_with_context` 返回前）**：
     - 当 `policy.interaction == HostInteraction::NonInteractive` 时，任何 `ApprovalRequired | WaitingHost` 强制折叠为 `PermissionVerdict::Deny`（`decision_source = "non_interactive_policy_fold"`）；
     - 早于 `child_dispatch.rs:175` preflight 执行，确保 `workspace_batch` 中单子项越界读仅该项失败、同批合法只读子项正常执行；
     - 保留 `dispatcher.rs:1677`（`!context.host_control_available`）作为纵深防御兜底（同步阻断 `timed_ask.rs:58-91` 3600s 阻塞等待）。

### 3.3 `pony-agent-core`：`Recipe` 契约、实例级 Prompt 与多消费点收口

#### 3.3.1 `Recipe` 契约定义与 5 配方 × 模块对照矩阵（纯模块级挂载，无行内特例）

在 `crates/pony-agent-core/src/agent/recipes.rs` 定义显式可编译契约：

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModuleId {
    FsRead,
    FsWrite,
    GitRead,
    GitReadExtensions,
    Shell,
    AskUser,
    PlanMode,
    Goal,
    Todo,
    Web,
    CoreUtility,
    ReadOnlySubagent,
    FullTeamOrchestration,
    AcpDelegate,
    McpOverlay,
}

#[derive(Clone, Debug)]
pub struct Recipe {
    pub id: &'static str,
    pub modules: &'static [ModuleId],
    pub base_policy: ExecutionPolicy,
}
```

5 个标准配方与模块挂载矩阵（`✓` 挂载 · `—` 物理不加载；`interactive_full` 共挂载 47 项内建 primitive，零重叠；`McpOverlay` 的只读/免审批投影规则由该配方的 `base_policy` 驱动）：

| 模块 (`ModuleId`) | `interactive_full` (Desktop/TUI/Server) | `headless_readonly` (CLI 只读 / PR Review) | `headless_workspace_write` (CLI 自动修复) | `background_worker` (后台子智能体) | `readonly_auditor` (只读审计子智能体) |
| :--- | :---: | :---: | :---: | :---: | :---: |
| `FsRead` | ✓ | ✓ | ✓ | ✓ | ✓ |
| `FsWrite` | ✓ | — | ✓ | ✓ | — |
| `GitRead` | ✓ | ✓ | ✓ | ✓ | ✓ |
| `GitReadExtensions` | — | ✓ | — | — | ✓ |
| `Shell` | ✓ | — | ✓ | ✓ | — |
| `AskUser` | ✓ | — | — | — | — |
| `PlanMode` | ✓ | — | — | — | — |
| `Goal` | ✓ | ✓ | ✓ | ✓ | — |
| `Todo` | ✓ | — | ✓ | ✓ | — |
| `Web` | ✓ | — | ✓ | ✓ | — |
| `CoreUtility` | ✓ | ✓ | ✓ | ✓ | ✓ |
| `ReadOnlySubagent` | — | ✓ | — | — | — |
| `FullTeamOrchestration` | ✓ | — | ✓ | — | — |
| `AcpDelegate` | ✓ | — | — | — | — |
| `McpOverlay` | ✓ | ✓ | ✓ | ✓ | — |
| **默认 `HostInteraction`** | `Interactive` | `NonInteractive` | `NonInteractive` | `NonInteractive` | `NonInteractive` |
| **默认 `PermissionProfile`** | `WorkspaceWrite` | `ReadOnly` | `WorkspaceWrite` | `WorkspaceWrite` | `ReadOnly` |

#### 3.3.2 实例级 Prompt、KV Cache 与双轨消费点收口

1. **实例级 Prompt 渲染与 `visible()` 统一（零破坏 PT1–PT6 与 4309 字节断言）**
   - 保留 `base_system_prompt()` / `agent_team_policy_prompt()` 面向默认全量配方的冻结行为。
   - 新增 `render_system_prompt_for(template, active_primitives: &BTreeSet<String>) -> Option<String>`：
     - 将既有 `visible()` 闭包（`prompt_contract.rs:176`）与 `{{tool:<primitive>}}` 渲染判定**统一收口到 `active_primitives.contains(primitive)`**（原全量渲染传入全部模型可见 primitive 集合，保持兼容）；未装配时整行安全剔除，不再走 `resolve_model_name` 的 `panic!` 路径（`prompt_contract.rs:245-253`）；
     - **空段兜底**：若模板渲染后不含任何有效条款/正文行（仅剩顶层段落标题或空白），整段返回 `None`，杜绝悬空标题；
     - 同步覆盖 `workspace_hotloader.rs:1683` 的 `CATALOG_HEADER_TEMPLATE`；
     - `TEAM_POLICY_TEMPLATE`（`system_prompt_template.rs:54-65`）**仅受 `FullTeamOrchestration` 门控**；`ReadOnlySubagent` 使用独立简短只读子智能体指引模板（仅引用 `{{tool:subagent}}`）。
2. **Prefix-Fork KV Cache 严格对齐与 `context.rs` 瘦身**
   - 先将 `stable_compaction_prefix` 等辅助函数从 `crates/pony-agent-core/src/agent/context.rs`（当前 2995 行）拆出至新文件 `agent/context_compaction_prefix.rs`，确保 `context.rs` 净减行，远离 3000 行 `size:check` 红线。
   - `CompactionPrefixContext`（`compaction_ops.rs:50`）与 `build_layered_turn_context` 统一消费轮初冻结的 `TurnCapabilitySnapshot`，保证主对话与 Prefix-Fork 压缩逐字节一致。
3. **补齐双轨消费点与子会话单调收紧**
   - `turn_prep.rs:319` 在 Wave 3 切换为读取 `TurnCapabilitySnapshot.model_tools`（不再直读全局 `surface_tool_definitions()`），使模型可见工具面与实例级 `ToolRegistrySnapshot` 彻底统一；
   - `CapabilityRegistry` 的 `ToolSearch`（`tool_exec.rs:344-363, 541-600`）与 `list_skills_for_planner`（`turn_prep.rs:324-340`）以 `TurnCapabilitySnapshot.active_primitives` + `ExecutionPolicy` 做交集过滤；
   - `LocalTurnPlanner`（`planner.rs:84-89, 243-320`）接入 `active_primitives`，未装配工具不得本地合成调用；
   - 将 `ExecutionPolicy` 穿透 `SubagentRunRequest`、`SubagentWorkerSpec`、`TeamState`、`execute_workflow` 与 `execute_acp_delegate`（`capabilities_hint` 与父 policy 求交），无条件执行 `parent_policy.narrow(&child_policy)`；
   - 移除 `runtime/mod.rs:534` 与 `pony-tui/bootstrap.rs:183` 的 `host_control_available: true` 硬编码，统一由 `ExecutionPolicy::is_interactive()` 派生。

### 3.4 `pony-cli`：启动期交互与运行时交互彻底解耦

新增 `crates/pony-cli/src/invocation_mode.rs`，严格区分两个正交概念：
- **启动期终端交互模式（`CliInvocationMode`）**：
  - `Headless`：满足 `-p`、piped stdin、`--output-format != text`、`--non-interactive`、`CI=true` 或 `!stdin.is_terminal()` 任一条件即进入；
  - `InteractiveRepl`：纯 `text` 且双端 TTY 且未满足上述条件；
  - `Server`：`ponycli serve` / `acp_server`。
- **健壮性与运行时映射**：
  1. `main.rs:253` 启动期交互式 provider 选择**仅在 `CliInvocationMode::InteractiveRepl` 下允许**；
  2. `main.rs:2505` 的 `read_stdin_if_piped()` 改为**仅在 `args.prompt.is_none()` 时读取**；
  3. **运行时 `HostInteraction` 与 `--permission-mode` 三档配方映射（M1）**：
     - `Server` ⇒ `Recipe::interactive_full`（`HostInteraction::Interactive`）；
     - `Headless` 与 `InteractiveRepl` 均映射到 `HostInteraction::NonInteractive`（注：本地 REPL 归入 `NonInteractive` 后不再挂载 `AskUser` / `PlanMode` / `AcpDelegate`，属刻意收口以杜绝无审批 UI 下的不可恢复挂起，非回归），按 `--permission-mode` 选择配方与策略：

     | `--permission-mode`（含历史别名） | 目标 `Recipe` | `ExecutionPolicy.profile` 覆写 | 行为要点 |
     | :--- | :--- | :--- | :--- |
     | `read-only` / `read_only` / `deny` | `Recipe::headless_readonly` | `PermissionProfile::ReadOnly` | 只读模块面 + `GitReadExtensions` + `ReadOnlySubagent` |
     | `workspace-write` / `workspace_write`（默认） | `Recipe::headless_workspace_write` | `PermissionProfile::WorkspaceWrite` | 工作区内读写与命令执行，禁止工作区外读取 |
     | `full-access` / `full_access` | `Recipe::headless_workspace_write` | 覆写为 `PermissionProfile::FullAccess` | 模块面同 `headless_workspace_write`，通过 `allows_external_read()` 放开工作区外读取（取代 `governed_executor.rs:482` 硬编码） |

- **CLI 参数完备化**：`--permission-mode <read-only|workspace-write|full-access>`（兼容 `deny` 别名）、`--allowed-tools`、`--disallowed-tools`、`--non-interactive`、`--max-tool-hops`（映射到 `ExecutionBudget.max_tool_hops`）；保留 `CliTurnSink` 对 `turn:suspended` → `ExitCode::PermissionDenied(6)` 的终态兜底。

---

## 4. 增量演进路线（拆细为低风险、独立可合入 Wave）

> **全局治理与回滚不变量**：
> 1. **零存储/线缆破坏**：不改动 `crates/pony-storage` 表结构与 `PendingControlRequest` / `cli-sessions.json` 格式，`DispatchContext` 新增字段全用 `#[serde(default, skip_serializing_if = "Option::is_none")]` 并跑 `npm run contract:check`，任意 Wave 可独立 `git revert`。
> 2. **可观测性声明、审批令牌与 `GATE_BASE`**：Wave 1a 开工时按规范创建 `backlog/log/<批次>.jsonl` 任务单；凡触及 CLI 参数、MCP 过滤、策略判定或工具面裁剪的 Wave，须同步更新 `docs/observability.yaml` 四维归属，**修改 `docs/observability.yaml` 的 commit message 必须包含 `[decl-change-approved]`**（`scripts/observability/gate.mjs:41` 强制校验，否则 exit 2），并执行 `GATE_BASE=origin/main node scripts/observability/gate.mjs`（避免本地多提交分支未设 `GATE_BASE` 时退回 `HEAD~1` 产生假绿）。
> 3. **红线人工合入与中间过渡态**：命中 `.github/redline-paths.txt` 的 Wave 均明确标注，走人工确认合入（不走 auto-merge）。Wave 2 合入后至 Wave 3 合入前存在短暂中间态——Dispatcher 快照已物理剔除禁用工具，但 `turn_prep.rs:319` 尚未切换至 `TurnCapabilitySnapshot`，模型输入面仍沿用旧全量列表；Wave 3 合入后彻底对齐。

| Wave | 核心交付 | 变更范围 & 红线标注 | 验收门禁 |
| :--- | :--- | :--- | :--- |
| **Wave 1a：契约与归约底座（Review 止血核心）** | 1. `pony-protocol` 新增 `ExecutionPolicy` / `HostInteraction` / `PermissionProfile`（`headless::PermissionMode` 设为类型别名）/ `ExecutionBudget`（保留 `max_tool_hops` 与 `max_tool_followups` 双字段）及 `narrow()`；<br>2. 移除 `runtime/mod.rs:534` 与 `pony-tui/bootstrap.rs:183` 硬编码；<br>3. `PolicyEngine` 落地 Stage-1 单调求交 + Stage-2 返回前归约（含 `TOOL_PLAN_CONTROL` 无头拒绝与 `FailClosedPermissionHandler`）。 | `pony-protocol`、`pony-tools`、`pony-agent-core`、`pony-tui`、`docs/observability.yaml`<br>**红线命中**：`**/governed_executor*`（需人工确认合并） | 1. 属性测试：`NonInteractive` 下遍历全工具/越界读/`ToolRule::Ask`/`ExitPlanMode`/`workspace_batch` 混合越界读，`turn:suspended` 与 `PendingControlRequest` 恒为 0；<br>2. `headless_contract.rs`、`npm run contract:check`、`GATE_BASE=origin/main node scripts/observability/gate.mjs`（含 `[decl-change-approved]`）全绿。 |
| **Wave 1b：`ponycli` 入口解耦与接入 `NonInteractive`** | 1. 新增 `CliInvocationMode`，修 `main.rs:253`（PTY 卡死）与 `main.rs:2505`（`-p`+pipe 死锁）；<br>2. `Headless` / `InteractiveRepl` 注入 `NonInteractive`，`serve` / `acp_server` 保持 `Interactive`；<br>3. `pr-review.mjs` 用既有 `--permission-mode deny` 直接生效零阻断。 | `crates/pony-cli/`、`docs/observability.yaml`<br>**红线命中**：无 | `p2_a_http_sse_server`、`p2_b_acp_server`、`crates/pony-cli/tests/cli_suite/cli_acceptance.rs` 全绿；新增 PTY+`-p` 缺 Key 立即 exit 3、`-p`+未关闭 pipe 不阻塞测试；`GATE_BASE=origin/main node scripts/observability/gate.mjs` 通过。 |
| **Wave 2：垂直能力包、`AgentAssembler`、`Recipe` 与子会话继承** | 1. `pony-tools/src/capabilities/` 建立 `CapabilityModule`（统一接收 `AssemblyContext` 与 `AgentAssembler`）、`AssembledCapabilities`、`PolicyHook` 及 `AgentAssembler`（**先全量 47 项定 winner/exposure，校验跨模块 primitive 唯一性，后子集裁剪 + `from_descriptors(recipe_snapshot_id)`**，复合工具权限集按 `active_primitives ∩ READ_ONLY_PRIMITIVES` 动态派生）；<br>2. 垂直拆出 §3.2 全部模块（含 `Goal`/`Todo` 分离、独立 `GitReadExtensionsModule` 且遵守 `Dynamic` 身份与 `product_visible_tool_name` 遥测规范、投影期过滤的 `McpOverlayModule`），并穿透 `trusted_skill_roots_with_policy` 的 `allow_global_skill_symlink_escape` 参数（M2）；<br>3. `pony-agent-core` 落地 `recipes.rs`（5 配方）、`ReadOnlySubagentModule` / `FullTeamOrchestrationModule` / `AcpDelegateModule`，并贯通子智能体/队友/`workflow`/`acp_delegate` 的 `narrow()` 继承（移除 `subagent_runtime.rs:1541` 硬编码 `None`）。 | `pony-tools/src/capabilities/`、`crates/pony-tools/src/{governed_executor.rs, path_permission.rs, skill_body.rs, workspace_hotloader.rs}`、`pony-agent-core/src/agent/{capabilities/, recipes.rs, subagent_runtime.rs, orchestration.rs, tools_orchestration.rs}`、`docs/observability.yaml`<br>**红线命中**：`**/governed_executor*`、`**/path_permission*`（需人工确认合并） | 1. **双序全量锚定门禁（N2）**：`AgentAssembler::assemble(Recipe::interactive_full)` 产出的 **(a) 模型工具面 `Vec<ToolDefinition>`（定义序）== TS1 `FROZEN_BUILTIN_SURFACE_ORDER` 47 项逐项含序相等**，且 **(b) `ToolRegistrySnapshot.descriptors`（产品槽位序）== `tool_surface_singularity.rs` `BUILTIN_GOLDEN` 47 项逐项含序相等并匹配 Golden Hash**；<br>2. **子集防漂移与 Dispatcher 物理裁剪门禁（H1/N1/N3）**：遍历全部 5 个 `Recipe`，断言无重复 primitive、任意存活产品名 winner 与全量 47 项一致（绝不出现 `Run -> time_now`）、**Dispatcher 快照**物理不含禁用工具；<br>3. `GitReadExtensionsModule` 注入对抗 / `validate_descriptor_identity` / `product_visible_tool_name` 遥测测试、`allow_global_skill_symlink_escape=false` 单测、`scripts/check-crate-layering.mjs`、`GATE_BASE=origin/main node scripts/observability/gate.mjs` 全绿。 |
| **Wave 3：实例级 Prompt、模型工具面切换与 KV Cache 对齐** | 1. 先从 `context.rs` 拆出 `context_compaction_prefix.rs`（净减行）；<br>2. `prompt_contract.rs` 新增 `render_system_prompt_for`（统一 `visible()` 至 `active_primitives`、未装配不 panic、含空段兜底），覆盖 `workspace_hotloader.rs:1683`；`TEAM_POLICY_TEMPLATE` 仅受 `FullTeamOrchestration` 门控，`ReadOnlySubagent` 用独立指引；<br>3. `turn_prep.rs:319` 改由轮初冻结的 `TurnCapabilitySnapshot` 提供模型工具面（不动 `TurnToolView`），透传主对话与 `CompactionPrefixContext`；<br>4. `CapabilityRegistry`（`ToolSearch` / `planner_skills`）与 `LocalTurnPlanner` 接入 `active_primitives` 交集过滤。 | `pony-tools/src/tools/prompt_contract.rs`、`workspace_hotloader.rs`、`pony-agent-core/src/agent/{context.rs, context_compaction_prefix.rs, planner.rs, runtime/{turn_prep.rs, compaction_ops.rs, tool_exec.rs}}`<br>**红线命中**：无 | 1. `crates/pony-agent-core/tests/tools_stop_suite/prompt_tool_consistency.rs`（PT1–PT6）、`context.rs:2829`（4309 字节断言）、`wave25_capability_honesty_test.rs` 全绿；<br>2. **模型工具面物理裁剪门禁（N3）**：全部 5 个 `Recipe` 下 `TurnCapabilitySnapshot.model_tools` 物理不含禁用工具定义，消除 Wave 2→3 中间态；<br>3. `size:check` 通过且 `context.rs` 行数净降；无头只读 Agent 主对话与 Prefix-Fork `stable_input_prefix` / 工具列表逐字节一致，无悬空标题。 |
| **Wave 4a：`ponycli` 配方切换与新参数上线** | 1. `ponycli` 组合根全面切换至 5 标准 `Recipe`（按 §3.4 三档映射表接入 `read-only`/`workspace-write`/`full-access`）；<br>2. 上线 `--non-interactive`、`--allowed-tools`、`--disallowed-tools`、`--max-tool-hops`（同提交更新 `docs/contracts/env-vars.json` 与 `docs/observability.yaml`，100% 兼容旧 `--permission-mode deny`）。 | `crates/pony-cli/`、`docs/contracts/env-vars.json`、`docs/observability.yaml`<br>**红线命中**：无 | `crates/pony-cli/tests/cli_suite/cli_acceptance.rs`、`crates/pony-cli/tests/cli_suite/ponycli_e2e_regression_test.rs`、`GATE_BASE=origin/main node scripts/observability/gate.mjs`（含 `[decl-change-approved]`）全绿；新增 `--permission-mode` 三档配方落点与 `allows_external_read()` 断言、无头只读并行 `subagent` 端到端测试，并显式记录 REPL 用户可见工具面收口（移除 `AskUser`/`PlanMode`/`AcpDelegate`）。 |
| **Wave 4b：`pr-review.mjs` 参数升级（独立合入）** | 待 Wave 4a 合入主干且 `pr-review.yml` 的 `trusted-base` `ponycli` 二进制缓存刷新后，升级 `scripts/pr-review.mjs` 显式传入 `--non-interactive` 与新参数。 | `scripts/pr-review.mjs`<br>**红线命中**：`scripts/pr-review*`（需人工确认合并） | `scripts/pr-review.mjs` 单测与真实 PR Review 工作流端到端 PASS。 |
| **Wave 5：收编旧碎片与最终清理** | 1. `SessionRolePreset::BackgroundWorker` / `ReadOnlyAuditor` 迁移至 `Recipe::background_worker` / `Recipe::readonly_auditor`；<br>2. 移除旧 `denied_tools` 手写黑名单、`subagent_runtime.rs` 冗余 `ToolSurfacePolicy` 重复过滤及散落 `== Some("full_access")` 硬编码；<br>3. 完成剩余内建工具模块垂直拆分。 | `pony-tools`、`pony-agent-core`<br>**红线命中**：`**/governed_executor*`（需人工确认合并） | 全量 `cargo test` + `npm run verify`（含 `check-crate-layering.mjs` / `size:check` / `contract:check`）+ clippy 零新增债。 |

---

## 5. 审核缺陷闭环总表（含自审与三轮外部实查审阅 `b67d1d69` / `bdad5a2d` / `c8b02392`）

| 审核来源 | 问题摘要 | 方案修订闭环 |
| :--- | :--- | :--- |
| 外部审阅 R1 H1–H3 & §三 & P2 | `from_builtin_definitions(subset)` 胜者漂移、`Recipe` 缺定义、`TurnToolView` 撞名、TS1 锚点、`PermissionMode` 双源、`--max-tool-hops` 字段映射、`acp_delegate` hint 门控、observability gate、CLI 成因定性及全部 P2 项 | 已在首轮修订（`03b9b432`）全部逐条吸收闭环 |
| 外部审阅 R2 N1–N7 | `AcpDelegateModule` 粒度与防重门禁、TS1 与 `BUILTIN_GOLDEN` 双序分离、Wave 2→3 物理裁剪分期、observability 令牌与 `GATE_BASE`、`RecipeExtension` 身份规范、`Goal`/`Todo` 分离、复合权限集动态派生 | 已在二轮修订（`ad4dfd19`）全部闭环并获 R3 实查通过 |
| 外部审阅 R3 **M1** | `--permission-mode full-access` 缺配方落点，5 配方默认 profile 无 `FullAccess` | §3.4 补齐三档 `--permission-mode` → `Recipe` + `profile` 映射表（`full-access` 落 `headless_workspace_write` + `FullAccess` 放开 `allows_external_read()`）；Wave 4a 增加三档断言 |
| 外部审阅 R3 **M2** | `allow_global_skill_symlink_escape` 未写清 `trusted_skill_roots_with_policy` 改动链，Wave 2 变更范围漏列 `path_permission.rs` / `skill_body.rs` / `workspace_hotloader.rs` | §3.1 补齐 `trusted_skill_roots_with_policy` 签名改动与调用点穿透链；Wave 2 变更范围补齐对应文件并加单测 |
| 外部审阅 R3 **M3** | `GitRead` 矩阵行仍带括号特例，且 `CapabilityModule::register` 缺配方上下文 | 拆出独立 `GitReadExtensionsModule`（`ModuleId::GitReadExtensions`）消除所有行内特例；`register` 统一接收 `AssemblyContext<'_>`（含 `recipe_id`、`policy`、`&mut AgentAssembler`） |
| 外部审阅 R3 **P2 (5 项)** | `ToolAssembler`/`AgentAssembler` 混用及缺类型签名；模块表缺 `McpOverlayModule` 行；3 处测试文件缺完整路径；REPL 工具面变化未在 Wave 4a 验收明示；`RecipeExtension` 遥测防误标为 `Run` | 全部 5 项逐条补齐至 §3.2、§3.4 与 §4 验收门禁 |
| 双路自审 Round 1–2 | Crate 单向依赖、Prefix-Fork KV Cache、`context.rs` 3000 行红线、Stage-1 单调求交、无 Shell 注入只读 Git、子会话 `narrow()`、47 项基数与空段兜底 | 均已保留并在本版中完整落地 |
