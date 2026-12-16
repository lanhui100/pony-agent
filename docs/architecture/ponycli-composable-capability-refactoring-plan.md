# Pony Agent 组合式能力装配与零阻断 CLI 增量重构方案（正式定稿）

- **状态**：Final / Approved（双路独立对抗审核均已 PASS：架构纯度与契约一致性 PASS · 安全边界与增量迁移 PASS）
- **日期**：2026-12-16
- **目标范围**：`pony-protocol`、`pony-tools`、`pony-agent-core`、`pony-cli`、`pony-tui`、`src-tauri`、`scripts/pr-review.mjs`
- **关联痛点**：`ponycli` 接入 Pony Agent Review 后仍可能被中间审批/交互阻断；现有工具装配呈“全量预装 + 运行期黑名单减法”形态，违背高内聚低耦合原则，造成无头场景 Token 浪费、契约漂移、子智能体权限逃逸与多处维护成本。

---

## 1. 背景与根因诊断（基于当前代码事实）

当前仓库中，决定“一个 Agent 能看到什么工具、提示词怎么说、调用时能否挂起审批”的逻辑被横向切裂为 6 处互不感知的机制：

1. **全量工具注册与全局缓存单例**
   - `crates/pony-tools/src/governed_executor.rs:769` 在 `build_governed_executor_with_hooks` 中无条件加载全量 `ToolRegistrySnapshot::builtin()`（真值源在 `crates/pony-protocol/src/tool_contract/contract.rs:267-271, 529`，当前共 47 项内建 primitive），全量注册 `Ask`、`ExitPlanModeHandler`、`Write`/`Edit`/`Run` 等所有 Handler。
   - `crates/pony-tools/src/mcp_config.rs:1215` 的 `surface_tool_definitions()` 基于进程级全局缓存返回 `builtin_tools() + MCP`，而非按当前 Agent 实例装配的能力面动态生成。
2. **宿主交互能力硬编码为 `true`**
   - `crates/pony-tools/src/dispatcher.rs:1677` 已预留 `!context.host_control_available` 守卫，但 `crates/pony-agent-core/src/agent/runtime/mod.rs:534`（及 `crates/pony-tui/src/tui/runtime_bridge/bootstrap.rs:183`）硬编码 `host_control_available: true`。
   - 同时 `dispatcher.rs:1838-1889` 对 `ExitPlanMode` 在 `Allow` 执行后独立触发 `persist_plan_review_request`（当 `host_control_available == false` 时 `exit_plan_mode.rs:62-70` 甚至直接返回 `Ok({ awaitingReview: true })` 误导模型）；`runtime/mod.rs:541-547` 对 `acp_delegate` 注入的 `DispatcherPermissionHandler` 会直接写 `PendingControlRequest` 轮询至超时。
3. **Model Surface、`CapabilityRegistry`、`LocalTurnPlanner` 与 Policy Gate 各自为政**
   - `turn_prep.rs:302` 的 `resolve_tool_surface_and_skills` 仅感知 `ToolSurfacePolicy` 与 `HarnessMode`，而 `ToolSearch` / `mcp_resource_read`（`tool_exec.rs:344-363, 541-600`）与 `planner_skills`（`turn_prep.rs:324-340`）直接查全量 `CapabilityRegistry`；`LocalTurnPlanner`（`planner.rs:84-89, 243-320`）直接查全局 `builtin_tool_surface()` 本地合成工具调用。
4. **子智能体 / 队友 / `workflow` / `acp_delegate` 派生链未继承父级权限边界**
   - `subagent_runtime.rs:1541` 硬编码 `tool_authorization_mode: None`；`orchestration.rs:2838-2860` 的队友驱动将 `parent_session_id` / `role_preset` / 预算全部置空；`tools_orchestration.rs:315-342` 的 `execute_workflow` 未接 `ToolExecutionContext`；`tools_orchestration.rs:213-228` 的 `execute_acp_delegate` 无条件授予可写 `WorkspaceFsHandler` 与可执行 `ManagedTerminalHandler`。
5. **提示词渲染未与实例装配面联动**
   - `crates/pony-tools/src/tools/prompt_contract.rs:192-216` 仅对 4 条 `{{guideline:<key>}}`（含 `plan_mode_scope` 等）按可见性删行，对 `{{tool:<primitive>}}`（如 `system_prompt_template.rs:30` 的 `{{tool:skill_load}}`、`TEAM_POLICY_TEMPLATE` 及 `workspace_hotloader.rs:1683` 的 `CATALOG_HEADER_TEMPLATE`）未支持实例级按需删行（查不到直接 `panic!`），且 `PendingHeader`（`prompt_contract.rs:179`）无法清理无冒号的顶层悬空段落标题。
   - `context.rs:455-464, 650-660` 与 `compaction_ops.rs:50`（`CompactionPrefixContext`）仍读全局 `OnceLock` 缓存 `base_system_prompt()`，未与实例级装配结果绑定。
6. **CLI 入口层存在多处隐蔽阻塞**
   - `crates/pony-cli/src/main.rs:253` 在 `text` + TTY 且未传 `--timeout-secs` 时会读 stdin 交互选 provider，即使已传 `-p` 或处于带 PTY 的 CI 环境也会卡死。
   - `crates/pony-cli/src/main.rs:2505` 无条件调用 `read_stdin_if_piped()`：当上游进程传了 `-p` 且 stdin 是未关闭 EOF 的 pipe 时，`read_to_string` 会永久阻塞。
   - `crates/pony-cli/src/main.rs:2554-2616` 的本地 `ponycli` REPL 并无审批/作答与 `graph_resume_ask` 续轮 UI，不能直接分配 `HostInteraction::Interactive`。

---

## 2. 架构目标与核心不变量

借鉴 DeepSeek Harness（DSH）的**空内核 + 垂直能力包 + 组合根做加法装配**思想，结合 Rust 静态类型、Workspace 分层与既有门禁约束，确立 6 条不可违背的架构不变量：

1. **静态边界装配期消灭（Zero-Load Principle）**：由 Agent 形态与启动参数静态决定的禁用能力（如无头下的 `Ask` / `PlanMode`、只读下的 `Write` / `Edit` / 通用 `Shell` / `acp_delegate`、无头未预授权的审批型 MCP 工具），**在装配期根本不加载**——不进实例级 `ToolRegistrySnapshot`、不进发给模型的 `ToolDefinition`、不进 `CapabilityRegistry` 可见面与 `LocalTurnPlanner`、不进实例级 System Prompt、不注册 Handler。0 Token 浪费、0 额外轮次。
2. **动态边界策略注入 + 单调求交门禁（Monotonic Gate Intersection）**：仅对已加载工具的**参数相关动态边界**（如 `Read` 越界读路径、`ToolRule::Ask`）保留运行期守卫；Stage-1 所有规则采用**单调收紧求交**（绝不允许白名单提前短路绕过只读/路径/Plan/Deny 门禁），Stage-2 在 `PolicyEngine::evaluate_with_context` **返回前**（早于 `child_dispatch.rs:175` preflight）将 `NonInteractive` 下的 `ApprovalRequired | WaitingHost` 折叠为 `PermissionVerdict::Deny`（普通 `ToolResult::Error` 回喂模型，单子项失败不影响 `BatchExecute` 同批合法只读子项）。
3. **Crate 分层零倒挂与存储格式零破坏**：
   - 严格保持 `pony-protocol` → `pony-tools` → `pony-agent-core` → `pony-cli`/`pony-tui`/`src-tauri` 单向依赖，绝不让 `pony-protocol` 反向依赖 `pony-tools`；
   - 保持 `pony-protocol::tool_contract::{builtin_tools, ToolRegistrySnapshot::from_builtin_definitions}` 为底层纯 Schema 目录真源，满足 ADR 0065 的 **47 项**内建 primitive 双射门禁（`contract_view_tests.rs:189`）、TS1–TS3 精确排序冻结与 `tool_surface_singularity.rs` Golden Hash；
   - **存储回滚不变量**：全程不修改 `crates/pony-storage` 表结构与 `PendingControlRequest` / `cli-sessions.json` 落盘格式，确保任意 Wave 可零状态污染 `git revert`。
4. **单调收紧（Monotonic Narrowing）**：宿主在组合根注入基础 `ExecutionPolicy`；子会话、子智能体、队友与 `workflow` 强制执行 `parent_policy.narrow(&child_policy)`，只可收紧（权限降级、交互关闭、预算取小 `min`），绝不可放宽。
5. **KV Cache 前缀稳定与既有门禁零破坏**：
   - `prepare_turn` 与 Prefix-Fork 压缩（`compaction_ops.rs:50`）共享同一份轮初冻结的 `TurnToolView` 与实例级 `rendered_base_prompt` / `rendered_team_policy`，确保主对话与压缩分叉点逐字节一致；
   - 保留全局 `base_system_prompt()` 冻结语义（保 PT1–PT6 与 `context.rs:2829` 的 4309 字节断言）；提前拆出 `context.rs` 辅助函数，确保不触碰 `size:check` 的 3000 行红线（`context.rs` 当前 2995 行）；
   - 保留 `CliTurnSink` 对 `turn:suspended` → `ExitCode::PermissionDenied(6)` 的终态映射（保 `headless_contract.rs` 契约测试与最后一道防死循环底线）。
6. **无 Shell 注入只读执行**：严禁对 `sh -lc` / `cmd /C` 使用字符串前缀白名单（如 `Run(git diff*)`）。无头只读模式不挂载通用 `ShellModule`，只按需挂载无 shell 直调（`Command::new("git").args(...)`）且做参数与环境变量清洗的 `GitReadModule`。

---

## 3. 目标架构设计（按 Crate 分层）

### 3.1 `pony-protocol`：纯值契约层（零业务逻辑、零反向依赖）

新增 `crates/pony-protocol/src/execution_policy.rs`（纯数据结构与单调求交函数）：

- `HostInteraction`：`Interactive` | `NonInteractive`
- `PermissionProfile`：`ReadOnly` | `WorkspaceWrite` | `FullAccess`（本期**不引入**边界模糊的 `Bypass` 档位；同步提供 `allows_external_read()` 取代散落的 `== Some("full_access")` 硬编码，保留 `OutsideWorkspaceWriteDenied`、`denied_run_command_reason` 与沙箱硬边界）
- `ToolSpecPattern`：纯值枚举 `ToolName(String)`（不含任何 Shell 语法解析逻辑）
- `ExecutionBudget`：统一 `timeout_secs: Option<u64>`、`max_tool_followups: Option<usize>`（CLI `--max-tool-hops` 绑定到此同一字段，消除双轨）、`max_tokens: Option<u64>`
- `ExecutionPolicy`：
  - `interaction: HostInteraction`
  - `profile: PermissionProfile`
  - `allowed_tools: Option<Vec<ToolSpecPattern>>`（`None` = 不限；`Some(...)` = 前置准入交集）
  - `disallowed_tools: Vec<ToolSpecPattern>`（黑名单，最高优先级拒绝）
  - `allow_global_skill_symlink_escape: bool`（桌面交互默认 `true`，`NonInteractive` 默认 `false`，收紧 `path_permission.rs:167-175` 的全局技能根软链接逃逸风险）
  - `budget: ExecutionBudget`
  - 提供纯函数 `ExecutionPolicy::narrow(&self, child: &ExecutionPolicy) -> ExecutionPolicy`：
    - `interaction`：`NonInteractive` 传染（父或子为 `NonInteractive` 则结果必为 `NonInteractive`）；
    - `profile`：取较严档位（`ReadOnly < WorkspaceWrite < FullAccess`）；
    - `disallowed_tools`：取并集；`allowed_tools`：取交集；
    - `allow_global_skill_symlink_escape`：逻辑与（`&&`）；
    - `budget`：各数值字段单调取小（有界覆盖 `None`，双有界取 `min`）。
- **保持底层真源不动**：`crates/pony-protocol/src/tool_contract/{contract.rs, schema.rs}` 继续作为 **47 个**内建工具 Descriptor 与冻结顺序的唯一纯契约目录，绝不反向依赖 `pony-tools`。

### 3.2 `pony-tools`：垂直能力包、装配器与两段式策略引擎

新增独立目录 `crates/pony-tools/src/capabilities/`（避免膨胀 `governed_executor.rs`）：

1. **`CapabilityModule` Trait（支持三类显式绑定 + 可选扩展工具，严守 PA-076 P2-6 禁双执行路径）**
   ```rust
   pub enum ToolBinding {
       Primitive { primitive: &'static str, handler: Arc<dyn PrimitiveToolHandler> },
       Composite { primitive: &'static str }, // 走 register_governed_composites
       RegistryMediated { primitive: &'static str }, // 仅暴露 Descriptor（如 tool_search / mcp_resource_read），显式禁注册 governed handler
       RecipeExtension { descriptor: ToolDescriptor, handler: Arc<dyn PrimitiveToolHandler> }, // Recipe 专属扩展工具（不进 builtin_tools() 47 项冻结表，按 (source_id, model_name) 追加于内建投影尾部）
   }

   pub trait CapabilityModule: Send + Sync {
       fn id(&self) -> &'static str;
       fn category(&self) -> CapabilityCategory;
       fn register(&self, assembler: &mut ToolAssembler);
       fn policy_hooks(&self) -> Vec<Arc<dyn PolicyHook>> { Vec::new() }
   }
   ```
2. **内建垂直能力包拆分（按 Crate 归属解耦）**
   - 位于 `pony-tools/src/capabilities/`：
     - `FsReadModule`：`Read` / `ReadDocument` / `ViewImage` / `Glob` / `Grep` / `ListFiles` + `PathGuardHook`（透传 `allow_global_skill_symlink_escape`）
     - `FsWriteModule`：`Write` / `Edit` / `Patch`
     - `GitReadModule`（**采用方案 A：零内建门禁扰动**）：
       - 优先收编复用既有内建只读工具 `TOOL_GIT_DIFF_REMOTE`（`GitDiff`，`tool_ids.rs:41` / `git_search.rs:101`）；
       - 若需补充只读 `git log / show / status / rev-parse / merge-base`，以 `ToolBinding::RecipeExtension` 仅在 `Recipe::headless_readonly` 挂载并追加于内建投影尾部（走 `wire_format.rs:215-220` 的 `external_views` 通道，不触碰 47 项内建双射、TS1–TS3 与 `tool_surface_singularity.rs` Golden Hash，也不影响 `Recipe::interactive_full`）；
       - **执行安全加固**：无 shell 直调 `Command::new("git").args(...)`，硬封禁 `--output` / `--ext-diff` / `-c` / `--exec-path` / `--git-dir` / `--work-tree`，拒绝以 `-` 开头的 ref/path 参数并在路径前强制插入 `--`，同时清理 `GIT_EXTERNAL_DIFF` / `GIT_PAGER` / `GIT_CONFIG_PARAMETERS` / `GIT_CONFIG_COUNT` 等环境变量。
     - `ShellModule`：`Run` / `Job`（含沙箱与破坏性命令守卫）
     - `AskUserModule`：`Ask` / `ask_user` / `echo_input`（仅 `Interactive` 宿主挂载）
     - `PlanModeModule`：`EnterPlanMode` / `ExitPlanMode` + Plan 写门禁钩子（仅 `Interactive` 宿主挂载）
     - `GoalTodoModule` / `WebModule` / `CoreUtilityModule`（含 `RegistryMediated` 的 `tool_search` / `mcp_resource_read`）
     - `McpOverlay`（见下第 3 点）
   - 位于 `pony-agent-core/src/agent/capabilities/`（利用 trait 开放性，消除对 `pony-acp` / `pony-agent-core` 的反向依赖）：
     - `ReadOnlySubagentModule`：仅注册受 `narrow()` 强制锁定为 `ReadOnly + NonInteractive` 的 `subagent`，专供 `Recipe::headless_readonly`（满足 `scripts/pr-review.mjs:459` 并行对抗复核契约，同时不暴露写/ACP 委派口）
     - `FullTeamOrchestrationModule`：`subagent` / `spawn_teammate` / `workflow` / `acp_delegate`（`ReadOnly` 下不挂载 `acp_delegate`；`NonInteractive` 下为 `runtime/mod.rs:541-547` 注入 `FailClosedPermissionHandler`，绝不写 `PendingControlRequest` 轮询）
3. **`AgentAssembler` 与 `AssembledCapabilities`（静态底座 + 受控动态 MCP 叠加层）**
   - **静态基础面**：按挂载模块声明的内建 primitive 集合，从 `pony_protocol::tool_contract::builtin_tools()` **严格按原索引顺序**投影出 `base_descriptors` 与 `base_model_tools`（满足 TS1–TS3 顺序冻结），调用 `ToolRegistrySnapshot::from_builtin_definitions(...)` 构造实例级快照，成对注册 Handler；`RecipeExtension` 工具按 `(source_id, model_name)` 稳定序追加于内建投影之后。
   - **动态外部 MCP 叠加层（兼容 `load_mcp_sources` 热重载）**：持有受 `ExecutionPolicy` 门控的原子版本化外部工具层；`HostControlPlane::load_mcp_sources`（`capability_commands.rs:113-128`）刷新时必须经当前 `ExecutionPolicy` 过滤（`NonInteractive` 下跳过未预授权且 `requires_approval == true` 的工具），按 `(source_id, model_name)` 排序更新叠加层，不再依赖全局 `surface_tool_definitions()` 单例缓存（旧函数保留为默认全量兼容壳）。
   - **轮初冻结 `TurnToolView`**：`prepare_turn` 轮初一次性拍平生成不可变 `TurnToolView`（含 `model_tools`、`active_primitives`、`tool_surface_is_dynamic`、`rendered_base_prompt: Arc<str>`、`rendered_team_policy: Option<Arc<str>>`），同时透传给主对话与 Prefix-Fork `CompactionPrefixContext`。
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
     - 因归约早于 `child_dispatch.rs:175` preflight，复合调用 `BatchExecute` 中单个越界项仅该项返回 `Deny`，同批合法只读子项正常执行；
     - 保留 `dispatcher.rs:1677`（`!context.host_control_available`）作为纵深防御兜底（同步阻断 `timed_ask.rs:58-91` 3600s 阻塞等待）。

### 3.3 `pony-tools/prompt_contract.rs` & `pony-agent-core`：实例级 Prompt 与多消费点收口

1. **实例级 Prompt 渲染与空段兜底（零破坏 PT1–PT6 与 4309 字节断言）**
   - 保留 `base_system_prompt()` / `agent_team_policy_prompt()` 面向默认全量配方的冻结行为。
   - 新增 `render_system_prompt_for(template, active_primitives: &BTreeSet<String>) -> Option<String>`：
     - 对 `{{guideline:<key>}}` 与 `{{tool:<primitive>}}` 统一按 `active_primitives.contains(primitive)` 判定，未装配则整行安全剔除（绝不 `panic!`）；
     - **空段兜底**：若模板渲染后不含任何有效条款/正文行（仅剩顶层段落标题或空白），整段返回 `None`，彻底杜绝悬空标题进入 System Prompt；
     - 同步覆盖 `workspace_hotloader.rs:1683` 的 `CATALOG_HEADER_TEMPLATE`。
   - **团队策略段与只读子智能体指引严格分离**：
     - `TEAM_POLICY_TEMPLATE`（`system_prompt_template.rs:54-65`）**仅受 `FullTeamOrchestrationModule` 门控**；
     - `ReadOnlySubagentModule` 使用独立的简短只读子智能体指引模板（仅引用 `{{tool:subagent}}`），不混用 `TEAM_POLICY_TEMPLATE`，避免正文全删残留悬空标题 `Agent Teams is available in this session`。
2. **Prefix-Fork KV Cache 严格对齐与 `context.rs` 瘦身**
   - 先将 `stable_compaction_prefix` 等辅助函数从 `crates/pony-agent-core/src/agent/context.rs`（当前 2995 行）拆出至新文件 `agent/context_compaction_prefix.rs`，确保 `context.rs` 净减行，远离 3000 行 `size:check` 红线。
   - `CompactionPrefixContext`（`compaction_ops.rs:50`）与 `build_layered_turn_context` 统一消费轮初冻结的 `TurnToolView`（含 `rendered_base_prompt`、`rendered_team_policy`、`model_tools`、`tool_surface_is_dynamic`），保证主对话与 Prefix-Fork 压缩逐字节一致。
3. **补齐双轨消费点**
   - `CapabilityRegistry` 的 `ToolSearch`（`tool_exec.rs:344-363, 541-600`）与 `list_skills_for_planner`（`turn_prep.rs:324-340`）以 `TurnToolView.active_primitives` + `ExecutionPolicy` 做交集过滤，防止被剔除的 MCP 工具或依赖被禁工具的 Skill 泄漏。
   - `LocalTurnPlanner`（`planner.rs:84-89, 243-320`）接入 `active_primitives`，未装配工具不得本地合成调用。
4. **子会话单调收紧全链路贯通**
   - 将 `ExecutionPolicy` 穿透 `SubagentRunRequest`、`SubagentWorkerSpec`、`TeamState` 与 `execute_workflow`，无条件执行 `parent_policy.narrow(&child_policy)`，彻底删除 `subagent_runtime.rs:1541` 的 `tool_authorization_mode: None` 与 `orchestration.rs:2838-2860` 的置空逻辑。
5. **消除两处生产硬编码**
   - 移除 `crates/pony-agent-core/src/agent/runtime/mod.rs:534` 与 `crates/pony-tui/src/tui/runtime_bridge/bootstrap.rs:183` 的 `host_control_available: true` 硬编码，统一由 `ExecutionPolicy::is_interactive()` 派生。

### 3.4 `pony-cli`：启动期交互与运行时交互彻底解耦

新增 `crates/pony-cli/src/invocation_mode.rs`，严格区分两个正交概念：
- **启动期终端交互模式（`CliInvocationMode`）**：
  - `Headless`：满足 `-p`、piped stdin、`--output-format != text`、`--non-interactive`、`CI=true` 或 `!stdin.is_terminal()` 任一条件即进入；
  - `InteractiveRepl`：纯 `text` 且双端 TTY 且未满足上述条件；
  - `Server`：`ponycli serve` / `acp_server`。
- **关键阻塞修复**：
  1. `main.rs:253` 启动期交互式 provider 选择**仅在 `CliInvocationMode::InteractiveRepl` 下允许**；
  2. `main.rs:2505` 的 `read_stdin_if_piped()` 改为**仅在 `args.prompt.is_none()` 时读取**（消除 `-p` + 未关闭 pipe 死锁）；
  3. **运行时 `HostInteraction` 映射**：
     - `Server`（`serve` / `acp_server`，具备 `/v1/sessions/:id/approvals` 与 ACP 审批回调）⇒ `HostInteraction::Interactive`（`Recipe::interactive_full`）；
     - `Headless` 与当前无审批续轮 UI 的 `InteractiveRepl` ⇒ `HostInteraction::NonInteractive`（按 `--permission-mode` 选 `Recipe::headless_readonly` 或 `Recipe::headless_workspace_write`，待未来 REPL 补齐终端审批 UI 后再单独开启 `Interactive`）。
- **CLI 参数完备化**：
  - `--permission-mode <read-only|workspace-write|full-access>`（保留 `deny` 作为 `read-only` 兼容别名）
  - `--allowed-tools`、`--disallowed-tools`、`--non-interactive`、`--max-tool-hops`（映射到 `ExecutionBudget.max_tool_followups`）
  - 保留 `CliTurnSink` 对 `turn:suspended` → `ExitCode::PermissionDenied(6)` 的终态兜底映射。

---

## 4. 增量演进路线（5 个独立可合入、零中断 Wave）

> **全局回滚不变量**：全部 Wave 不改动 `crates/pony-storage` 表结构与 `PendingControlRequest` / `cli-sessions.json` 格式，任意 Wave 可独立 `git revert`。命中 `.github/redline-paths.txt` 的 Wave 均明确标注，按规范走人工确认合入（不走 auto-merge）。

| Wave | 核心交付 | 变更范围 & 红线标注 | 验收门禁 |
| :--- | :--- | :--- | :--- |
| **Wave 1：立即止血 + 契约与归约底座** | 1. `pony-protocol` 新增 `ExecutionPolicy` / `HostInteraction` / `PermissionProfile` / `ExecutionBudget` 及 `narrow()`；<br>2. 移除 `runtime/mod.rs:534` 与 `pony-tui/bootstrap.rs:183` 硬编码，由 `ExecutionPolicy` 派生；<br>3. `PolicyEngine` 落地 Stage-1 单调求交 + Stage-2 返回前归约（含 `TOOL_PLAN_CONTROL` 无头拒绝与 `FailClosedPermissionHandler`）；<br>4. **前移 `ponycli` 止血**：落地 `CliInvocationMode`，修 `main.rs:253`（PTY 卡死）与 `main.rs:2505`（`-p`+pipe 死锁），`Headless`/`InteractiveRepl` 注入 `NonInteractive`，`serve`/`acp_server` 保持 `Interactive`；<br>5. 贯通子智能体/队友/`workflow` 的 `narrow()` 继承，移除 `subagent_runtime.rs:1541` 硬编码 `None`。 | `pony-protocol`、`pony-tools`（新增策略模块 + `governed_executor.rs` 接线）、`pony-agent-core`、`pony-cli`、`pony-tui`<br>**红线命中**：`**/governed_executor*`（需人工确认合并） | 1. 属性测试：`NonInteractive` 下遍历全工具/越界读/`ToolRule::Ask`/`ExitPlanMode`/`BatchExecute` 混合越界读，`turn:suspended` 与 `PendingControlRequest` 恒为 0；<br>2. `headless_contract.rs`、`p2_a_http_sse_server`、`p2_b_acp_server` 全绿；<br>3. `pr-review.mjs` 用旧参数 `--permission-mode deny` 直接享受零阻断。 |
| **Wave 2：垂直能力包、`AgentAssembler` 与 `GitReadModule`** | 1. `pony-tools/src/capabilities/` 建立 `CapabilityModule`（支持 `Primitive`/`Composite`/`RegistryMediated`/`RecipeExtension`）与 `AgentAssembler`；<br>2. 垂直拆出 `AskUserModule`、`PlanModeModule`、`FsReadModule`、`FsWriteModule`、`GitReadModule`（收编 `TOOL_GIT_DIFF_REMOTE` + 扩展只读命令走 `RecipeExtension`、无 shell 直调且清洗参数/环境变量）、`ShellModule`、`McpOverlay`；<br>3. `pony-agent-core/src/agent/capabilities/` 拆出 `ReadOnlySubagentModule` 与 `FullTeamOrchestrationModule`；<br>4. `McpOverlay` 接入 `load_mcp_sources` 热重载并受 `ExecutionPolicy` 过滤。 | `pony-tools/src/capabilities/`、`pony-agent-core/src/agent/capabilities/`、`recipes.rs`、`governed_executor.rs`、`mcp_config.rs`<br>**红线命中**：`**/governed_executor*`、`**/path_permission*`（需人工确认合并） | 1. 快照测试验证全量装配产物与 `builtin_tools()` **47 项**双射、TS1–TS3 顺序及 `tool_surface_singularity.rs` Golden Hash 逐项一致；<br>2. `Recipe::headless_readonly` 产物中 `Ask`/`PlanMode`/`FsWrite`/`Shell`/`acp_delegate` 在 Registry 与 `model_tools` 中物理不存在；<br>3. `GitReadModule` 注入对抗测试（`--output`/`-c`/`--ext-diff`/`-` 前缀 ref/危险环境变量全拒）；<br>4. `scripts/check-crate-layering.mjs` 通过。 |
| **Wave 3：实例级 Prompt、双轨消费点与 KV Cache 对齐** | 1. 先从 `context.rs` 拆出 `context_compaction_prefix.rs`（净减行）；<br>2. `prompt_contract.rs` 新增 `render_system_prompt_for`（含空段兜底），同步覆盖 `workspace_hotloader.rs:1683`；`TEAM_POLICY_TEMPLATE` 仅受 `FullTeamOrchestrationModule` 门控，`ReadOnlySubagentModule` 使用独立简短指引；<br>3. `turn_prep.rs` 轮初冻结 `TurnToolView` 并透传至主对话与 `CompactionPrefixContext`；<br>4. `CapabilityRegistry`（`ToolSearch` / `planner_skills`）与 `LocalTurnPlanner` 接入 `active_primitives` 交集过滤。 | `pony-tools/src/tools/prompt_contract.rs`、`workspace_hotloader.rs`、`pony-agent-core/src/agent/{context.rs, context_compaction_prefix.rs, planner.rs, runtime/{turn_prep.rs, compaction_ops.rs, tool_exec.rs}}`<br>**红线命中**：无 | 1. `tests/prompt_tool_consistency.rs`（PT1–PT6）与 `context.rs:2829`（4309 字节断言）全绿；<br>2. `size:check` 通过且 `context.rs` 行数净降；<br>3. 新增契约测试：无头只读 Agent 的主对话与 Prefix-Fork 压缩 `stable_input_prefix` / 工具列表逐字节一致，且无 `Agent Teams` 悬空标题或未装配工具条款。 |
| **Wave 4a：`ponycli` 配方切换与新参数上线** | 1. `ponycli` 组合根全面切换至 `Recipe::headless_readonly` / `Recipe::headless_workspace_write` / `Recipe::interactive_full`；<br>2. 上线 `--non-interactive`、`--allowed-tools`、`--disallowed-tools`、`--max-tool-hops`（100% 兼容旧 `--permission-mode deny`）。 | `crates/pony-cli/`<br>**红线命中**：无 | `cli_acceptance.rs`、`ponycli_e2e_regression_test.rs` 全绿；新增 PTY+`-p` 缺 Key 立即 exit 3、`-p`+未关闭 pipe 不阻塞、无头只读并行 `subagent` 端到端测试。 |
| **Wave 4b：`pr-review.mjs` 参数升级（独立合入）** | 待 Wave 4a 合入主干且 `pr-review.yml` 的 `trusted-base` `ponycli` 二进制缓存刷新后，升级 `scripts/pr-review.mjs` 显式传入 `--non-interactive` 与新参数。 | `scripts/pr-review.mjs`<br>**红线命中**：`scripts/pr-review*`（需人工确认合并） | `scripts/pr-review.mjs` 单测与真实 PR Review 工作流端到端 PASS。 |
| **Wave 5：收编旧碎片与最终清理** | 1. `SessionRolePreset::BackgroundWorker` / `ReadOnlyAuditor` 迁移至 `Recipe::background_worker` / `Recipe::readonly_auditor`；<br>2. 移除旧 `denied_tools` 手写黑名单、`subagent_runtime.rs` 冗余 `ToolSurfacePolicy` 重复过滤及散落 `== Some("full_access")` 硬编码；<br>3. 完成剩余内建工具模块垂直拆分。 | `pony-tools`、`pony-agent-core`<br>**红线命中**：`**/governed_executor*`（需人工确认合并） | 全量 `cargo test` + `scripts/check-crate-layering.mjs` + `size:check` + clippy 零新增债。 |

---

## 5. 双路对抗审核缺陷闭环记录

| 审核轮次与来源 | 原问题摘要 | 最终架构级闭环方案 |
| :--- | :--- | :--- |
| Round 1 · 审核1 P0-1 / 审核2 P0-5 | `pony-protocol` 反向依赖 `pony-tools` 及 `TeamOrchestrationModule` 放错 crate | 保持 `pony-protocol` 为纯内建目录真源；`TeamOrchestrationModule` / `ReadOnlySubagentModule` 置于 `pony-agent-core` 实现 |
| Round 1 · 审核1 P0-2 | Prefix-Fork 压缩未接实例级 Prompt；`context.rs` 2995 行临近 3000 行红线 | 轮初冻结 `TurnToolView` 透传 `CompactionPrefixContext`；Wave 3 先拆出 `context_compaction_prefix.rs` 实现净减行 |
| Round 1 · 审核1 P0-3 | `prompt_contract.rs` `{{tool:...}}` 未支持删行；PT5 / 4309 字节断言；`BASE_PROMPT` 实无 `Ask` | 保留全局 `base_system_prompt()` 冻结语义；新增实例级 `render_system_prompt_for` 统一安全删行并覆盖 `workspace_hotloader.rs:1683` |
| Round 1 · 审核2 P0-1 | Stage-1 优先级倒置，`allowed_tools` 会短路绕过只读/路径/Plan/Deny | 改为单调求交门禁，`allowed_tools` 仅做前置准入不提前 `Allow` |
| Round 1 · 审核2 P0-2 | `Run(git diff*)` 字符串前缀匹配易被 Shell 注入与 Git 参数写盘绕过 | 严禁对 `sh -lc`/`cmd /C` 做前缀白名单；无头只读改挂无 shell 直调且清洗参数/环境变量的 `GitReadModule` |
| Round 1 · 审核2 P0-3 | 子智能体/队友/`workflow`/`acp_delegate` 提权与轮询挂起；与 `pr-review.mjs` 并行复核冲突 | 全链路透传 `ExecutionPolicy::narrow`；拆分 `ReadOnlySubagentModule`；无头下 ACP 注入 `FailClosedPermissionHandler` |
| Round 1 · 审核2 P0-4 | `InteractiveRepl` 无审批 UI 不应配 `Interactive`；`Bypass` 边界未定义 | 解耦启动期 TTY 交互与运行态 `HostInteraction`（REPL 暂用 `NonInteractive`）；本期移除 `Bypass` 并统一 `allows_external_read()` |
| Round 1 · 全部 P1 / P2 | `CapabilityRegistry`/`ToolSearch`/`LocalTurnPlanner` 双轨、`ExitPlanMode` Wave1 漏网、`-p`+pipe 死锁、MCP 热重载、红线路径与 `pr-review` 两段发布、软链接逃逸与 `BatchExecute` preflight 顺序 | 全部纳入 §2–§4 显式设计、Wave 1 前移止血、Wave 4a/4b 分段合入与验收门禁 |
| Round 2 · 审核1 P1-1 | `GitReadModule` 注册归属未锁定，且当前内建 primitive 总数为 47 项（非 46 项） | 修正为 47 项；锁定方案 A（复用 `TOOL_GIT_DIFF_REMOTE` + 新增只读命令走 `ToolBinding::RecipeExtension` 尾部追加，零扰动 47 项冻结面与 Golden Hash） |
| Round 2 · 审核1 P1-2 | `ReadOnlySubagentModule` 门控 `TEAM_POLICY_TEMPLATE` 会残留悬空标题 | `TEAM_POLICY_TEMPLATE` 仅受 `FullTeamOrchestrationModule` 门控；`ReadOnlySubagentModule` 使用独立简短指引；`render_system_prompt_for` 增加空段兜底返回 `None` |
