# ponycli 组合式能力装配方案审阅报告（2026-12-16）

> 审阅对象：[`2026-12-16-ponycli-composable-capability-refactoring-plan`](../../.agents/notes/proposed/architecture/2026-12-16-ponycli-composable-capability-refactoring-plan.md)（ADR，Status: proposed）与其配套设计稿 [`ponycli-composable-capability-refactoring-plan.md`](../architecture/ponycli-composable-capability-refactoring-plan.md)。
> 审阅分支：`docs/ponycli-composable-capability-refactoring-plan`，两轮对同一份方案：
> - **第一轮** @ `94a34612`（基于 `f9396e54`，+245 行）→ 3 硬伤 + 7 结构性漏洞 + 13 细节，见 §一–§六；
> - **第二轮** @ `03b9b432`（+261/−113 修订版）→ 上轮全部实质闭环，新发现 4 必修 + 3 建议，见 **§七**；
> - **第三轮** @ `ad4dfd19`（N1–N7 修订版，+62/−43）→ 上轮全部实质闭环，新发现 3 项 P1 + 5 项 P2，见 **§八**。
>
> 审阅日期：2026-12-16。全部结论均为对仓库真实文件的实查，复现命令见各轮附录。
> **结论：通过，可以实施。** 三轮累计：3 硬伤 + 7 结构性漏洞 + 13 细节 + 4 必修 + 3 建议（第一、二轮）全部实质闭环；第三轮剩余 3 项 P1 均为「补一张映射表 / 补两个文件到变更范围 / 改一个函数签名」的文档级补充，可在对应 Wave 的首个 PR 内消化，不构成方案重做。本报告作为该方案的审阅证据随分支留档。

---

## 一句话结论

**第一轮（对 `94a34612`）**：核心动作「按配方裁剪工具面」用错了机制——`from_builtin_definitions` 不是「照抄传入集合」，而是**按传入集合重新计算产品名胜者**，子集配方会让被裁剪掉的工具名静默顶替到别的 primitive 上（`Run` 变成读时钟、`Read` 变成分段读取器）。

**第二轮（对 `03b9b432`）**：该机制已被正确改为「先全量定胜者、后子集裁剪 + `from_descriptors`」，`Recipe` 契约与 5 配方矩阵补齐、冻结面改名避开 `TurnToolView`——**第一轮 3 硬伤 + 7 漏洞 + 13 细节全部实质闭环**。剩余 4 项（N1–N4，见 §七）是会让 Wave 首个 PR 直接打红的验收口径问题，修完即可开工。

---

## 一、事实核查（方案引用 vs 仓库实况）

方案对代码的引用密度很高（两个文件共 245 行里 60+ 处 `file:line`），逐条核验结果如下。**判定符号**：✅ 精确命中／△ 需修正／❌ 不成立。

| 方案说法 | 实查结果 | 判定 |
| :--- | :--- | :--- |
| 当前 47 项内建 primitive | `crates/pony-tools/src/tools/contract_view_tests.rs:158-160` 与 `:186-189` 双处 assert 47；`crates/pony-agent-core/tests/tools_stop_suite/tool_surface_singularity.rs:411` assert 47；TS1 冻结表经脚本数得 47 条 | ✅ 数字正确（Round 2 的 45→47 修正有效） |
| `governed_executor.rs:769` 无条件加载全量 `ToolRegistrySnapshot::builtin()` | 769-771 行确认，在 `build_governed_executor_with_hooks` 内 | ✅ |
| `mcp_config.rs:1215` `surface_tool_definitions()` 走进程级缓存 | 1215 函数体 + 1216 `tool_surface_cache().lock()` 确认 | ✅（注：同处 1209 行注释仍写"内建 45 项"，已过期；方案写 47 是对的） |
| `dispatcher.rs:1677` 已预留 `!context.host_control_available` 守卫 | 1677 行确认 | ✅ |
| `runtime/mod.rs:534` 与 `pony-tui/runtime_bridge/bootstrap.rs:183` 硬编码 `host_control_available: true` | 两处均确认 | ✅（其余出现点皆在 tests/ 内） |
| `exit_plan_mode.rs:62-70` 返回 `awaitingReview: true` | 第 64 行确认；但归因需修正，见 §三-e | △ |
| `dispatcher.rs:1838-1889` ExitPlanMode 独立触发 `persist_plan_review_request` | 1839-1889 确认（含 `is_plan_control_host` 门控与 `persist_plan_review_request` 定义起点 1893） | ✅ |
| `turn_prep.rs:302` / `:324-340`、`tool_exec.rs:344-363` / `:541-600`、`planner.rs:84-89` / `:243-320` | 四处函数体全部命中 | ✅ |
| `subagent_runtime.rs:1541` `tool_authorization_mode: None` | 1541 行确认 | ✅ |
| `orchestration.rs:2838-2860` 队友驱动置空 parent/role_preset | 2847（`parent_session_id: None`）、2858（`role_preset: None`）确认 | ✅ |
| `tools_orchestration.rs:315-342` `execute_workflow` 未接 `ToolExecutionContext` | 第 315 行函数签名确认 | ✅ |
| `tools_orchestration.rs:213-228` `execute_acp_delegate` **无条件**授予 fs/terminal handler | 214/223 两行均为 `spec.capabilities_hint.{fs,terminal}.then(...)`；`AcpCapabilitiesHint` 默认 false；`pony-acp/src/client.rs:364` 明写 `caps = hint ∧ handler` → **不是无条件** | ❌ |
| `prompt_contract.rs:192-216` 仅对 4 条 `{{guideline:}}` 按可见性删行 | `render_line_with` 在 190-216；`GUIDELINES` 在 33-53 恰为 4 条（`todo_task_planning` / `goal_anchoring` / `goal_lifecycle` / `plan_mode_scope`） | ✅ |
| `prompt_contract.rs:179` `PendingHeader` 无法清理无冒号的顶层悬空标题 | 179-183 行确认（判定条件是 `"- " 开头且 ":" 结尾`） | ✅ |
| `system_prompt_template.rs:30` / `:54-65`、`workspace_hotloader.rs:1683` | 三处命中（`{{tool:skill_load}}` 在 30、`TEAM_POLICY_TEMPLATE` 在 54、`CATALOG_HEADER_TEMPLATE` 在 1681-1684） | ✅ |
| `context.rs:455-464` / `:650-660` 读全局 `OnceLock`、`:2829` 4309 字节断言 | 460/461 行确认读 `base_system_prompt()`；650 行 `stable_compaction_prefix`；2829 行 `assert_eq!(base_system_prompt().len(), 4309)` | ✅ |
| `context.rs` 当前 2995 行、`size:check` 阈值 3000 | `wc -l` = 2995；`scripts/check-file-size.mjs` 默认 `--max-file-lines 3000`，且 `scripts/file-size-baseline.json` 无 context.rs 条目 → 余量仅 5 行 | ✅ 判断准确 |
| `compaction_ops.rs:50` `CompactionPrefixContext`、`path_permission.rs:167-175` 技能根软链 | 两处命中（`path_permission.rs:168` 的 `is_read_within_trusted_skill_roots`） | ✅ |
| `main.rs:253` PTY 卡死、`:2505` `read_stdin_if_piped()`、`:2554-2616` REPL 无审批 UI | 三处命中 | ✅（实际影响面见 §三-g） |
| `tool_ids.rs:41` `TOOL_GIT_DIFF_REMOTE`、`git_search.rs:101`、`wire_format.rs:215-220` external_views | 三处命中 | ✅ |
| `capability_commands.rs:113-128` `load_mcp_sources`、`child_dispatch.rs:175` preflight、`timed_ask.rs:58-91` | 三处命中 | ✅ |
| `scripts/pr-review.mjs:459` 并行对抗复核契约 | 459 行原文逐字命中 | ✅ |
| 红线命中 `**/governed_executor*`、`**/path_permission*`、`scripts/pr-review*` | 与 `.github/redline-paths.txt` 第 2/1 段条目逐条一致 | ✅ |
| `p2_a_http_sse_server` / `p2_b_acp_server` / `headless_contract.rs` 为既有门禁且 suspended→exit 6 | 三文件存在；`headless.rs:120` `ExitCode::PermissionDenied => 6`、`:329` `TurnStatus::Suspended => ExitCode::PermissionDenied` | ✅ |
| `scripts/check-crate-layering.mjs` 与 `size:check` 可作验收门 | 两者存在且已进 `npm run verify`（`package.json:88`） | ✅ |
| ADR 格式与状态 | 在 `94a34612` 上跑 `npm run adr:check` → verify-note 1.1–1.10 全通过、归档封印 121 条一致；`Status: proposed` 与 `.agents/notes/proposed/` 目录自洽 | ✅ |

**判断：这份方案不是"凭印象写的"。** 60+ 处引用里只有 2 处不成立（`acp_delegate` 的"无条件"、`exit_plan_mode` 的归因），其余行号在 ±3 行内。这在本仓的方案文档里属于上游水平。

---

## 二、硬伤（会直接让实施走错）

### H1（最高优先）子集装配会让工具名静默漂移

**方案原文**（§3.2.3）：按挂载模块声明的内建 primitive 集合，从 `builtin_tools()` 严格按原索引顺序投影出 `base_descriptors`/`base_model_tools`，调用 `ToolRegistrySnapshot::from_builtin_definitions(...)` 构造实例级快照。

**这条机制不成立。** `from_builtin_definitions` 的 exposure 与模型可见名不是"照抄传入顺序"，而是**按传入集合重新算产品名胜者**：

1. `crates/pony-protocol/src/tool_contract/contract.rs:271-295`：先按产品名（`contract.name`）分组，用 `contract_priority` 选 winner；
2. `contract.rs:301-311`：`exposure = if winner==primitive { tool_exposure_for_name } else { Internal }`；
3. 同名产品的优先级是**故意分级**的（`schema.rs:1171-1210` + `names.rs:266-300` 的多对一映射）：
   - 产品名 `Run` ← `workspace_run_command`（100）／`time_now`（10，`names.rs:268-269`）
   - 产品名 `Ask` ← `ask_user`（110）／`echo_input`（100，`names.rs:270-271`）
   - 产品名 `Read` ← `gather_context`（100）／`read_file`（40）／`read_file_segment`（30）
   - 产品名 `List` ← `list_files`（100）／`path_info`（20）

**后果**（举最刺的一例）：`Recipe::headless_readonly` 不挂 `ShellModule` → 集合里没有 `workspace_run_command`，但 `CoreUtilityModule` 挂着 `time_now` → 产品名 `Run` 的 winner 变成 `time_now` → **模型看到一个叫 `Run` 的工具，实际只是读时钟**。同理，只挂 `read_file_segment` 会让 `Read` 变成分段读取器；只挂 `path_info` 会让 `List` 变成路径查询。

而方案 §四 的验收只写了"全量装配产物与 47 项双射"，**没有任何子集配方断言**，所以这类漂移不会被任何现有门禁拦住，只会在某个 `Recipe` 上线后以"模型老是调 `Run` 却拿不到命令输出"的形态暴露。

**建议**：把"winner/exposure 计算"与"集合裁剪"两步分开——先按**全量** `builtin_tools()` 定 winner、exposure 与顺序，再做集合过滤；并在 Wave 2 验收加一条子集断言：任何配方下，若某产品名的 winner primitive 与全量不同，直接 fail。

### H2　`Recipe` 是空转发：全文 10 处引用、零处定义

`Recipe::headless_readonly` / `headless_workspace_write` / `interactive_full` / `background_worker` / `readonly_auditor` 被当作既定类型引用（设计稿 §3.4、§四 Wave 2/4a/5），Wave 2 变更范围还列了 `recipes.rs`；但**§三 目标架构里没有 Recipe 的字段、归属 crate、与 `ExecutionPolicy`／模块集合的关系**。全仓 `grep -rn "enum Recipe\|struct Recipe"` = 0。

Wave 4a「按 `--permission-mode` 选 Recipe」与 Wave 5「`SessionRolePreset` 迁移到 Recipe」都压在它上面，实施者拿不到可编译的契约。

**建议**：补一小节给 `Recipe` 定型签名（例如 `struct Recipe { id: &'static str, modules: &'static [...], policy: ExecutionPolicy }`），并给出 5 个配方 × 模块的对照表：哪个模块挂在哪个配方下、哪个配方刻意不挂。

### H3　`TurnToolView` 名字已被占用，且占用者是另一套语义

方案 §3.3/§3.2.3 要"轮初冻结 `TurnToolView`（含 `model_tools`、`active_primitives`、`rendered_base_prompt`、`rendered_team_policy`、`tool_surface_is_dynamic`）"。

但 `crates/pony-protocol/src/tool_contract/contract.rs:734-756` **已有** `TurnToolView { snapshot_id, direct_descriptor_ids, elevated_descriptor_ids }`，它是 dispatcher 的**模型来源授权面**：`dispatcher.rs:544`（字段）、`:924`（`set_turn_view`）、`:928`（`turn_view()`），`require_snapshot`（`:801`）做快照一致性 fail-closed，`crates/pony-agent-core/tests/runtime_suite/wave25_capability_honesty_test.rs` 还断言 provider 投影必须与它是同一份。

把 prompt/model_tools 塞进这个类型会同时污染授权面语义并破坏 `require_snapshot` 的不变量。
**建议**：冻结面用新名字（`TurnCapabilitySnapshot` 之类），并在方案里显式写明「`pony_protocol::tool_contract::TurnToolView` 不动」。

---

## 三、结构性漏洞（会让门禁变绿但失效）

### a　TS1/TS2 仍锚在旧的全量壳函数上 → 装配器完全不受门禁约束

`crates/pony-agent-core/tests/tools_stop_suite/tool_surface_order_contract.rs:71-74` 的 `surface_names()` 直接调 `surface_tool_definitions()`。方案说"旧函数保留为默认全量兼容壳"——那么 Wave 2 之后 **TS1/TS2 测的是壳、不是真实装配路径**，"既有契约零破坏"就退化成"零覆盖"。

**建议**：验收里加"装配器全量配方输出 == TS1 冻结表（逐项、含顺序）"，否则 §四 Wave 2 验收第 1 条不构成证据。

### b　`RecipeExtension` 与 `from_builtin_definitions` 拼不起来

`from_builtin_definitions` 只吃 `Vec<ToolDefinition>`，且 **snapshot_id 硬编码**为 `"builtin-tool-catalog-v1"`（`contract.rs:363`）；往内建投影尾部追加外部 descriptor 只能走 `from_descriptors` / `swap_tool_surface`。另外 `wire_format.rs:210-223` 的外部通道条件是 `registry.resolve(name).is_none()`，若扩展工具与某个内建产品名撞名会被静默丢弃；`is_internal_builtin_tool_name`（`wire_format.rs:326`）还会挡掉 canonical 到 `Internal` 的名字。

**建议**：把"扩展工具如何进入实例快照 + snapshot_id 如何随配方变化"写成明确步骤（如 `snapshot_id = format!("recipe:{}@v1", recipe.id)`），别只写"追加于内建投影尾部"。

### c　`PermissionProfile` 与既有 `PermissionMode` 会形成第二套真源

`crates/pony-agent-core/src/agent/headless.rs:232-241` 已有 `PermissionMode { ReadOnly, WorkspaceWrite, FullAccess }`，`FromStr` 别名（244-262，含 `deny`/`read-only`/`read_only`）与 `tool_authorization_mode()`（269-276）都已就位，且 `headless_contract.rs:803-831` 与 `docs/contracts/env-vars.json` 都在断言这套字符串口径。

方案在 `pony-protocol` 再造 `PermissionProfile` 三档，却只写"保留 `deny` 作为 `read-only` 兼容别名"，没交代 `PermissionMode` 是废弃、保留为别名、还是迁移——**这正是方案自己批判的"双轨"**。

**建议**：明确迁移路径（`pub type PermissionMode = PermissionProfile;` 或删除并同提交改 `headless_contract` + env-vars 契约）。

### d　`--max-tool-hops` 映射到 `max_tool_followups` 属语义错配

方案说"CLI `--max-tool-hops` 绑定到 `ExecutionBudget.max_tool_followups`，消除双轨"。但代码里这是**两个独立的门**：

- `crates/pony-agent-core/src/agent/runtime/limits.rs:261` `max_tool_hops_per_turn()`（env `PONY_AGENT_MAX_TOOL_HOPS_PER_TURN`，`limits.rs:8`）
- `limits.rs:291` `max_tool_followups_per_turn()`（env `PONY_AGENT_MAX_TOOL_FOLLOWUPS_PER_TURN`，`limits.rs:14`）

两者在 `turn_stream.rs:131` 与 `:1169`/`:1195` 分别独立判定，且都登记在 `docs/contracts/env-vars.json:77,85` 的对外契约里。把 hops 压进 followups 字段（字段名也不对）会改变现有 env 契约语义。

**建议**：`ExecutionBudget` 保留 `max_tool_hops` 与 `max_tool_followups` 两个字段，CLI 参数映射到同名者；env-vars.json 同提交更新。

### e　`acp_delegate` 的"无条件授予"是误判，会误导实施去删掉正确的守卫

方案 §1.4 称 `tools_orchestration.rs:213-228` 的 `execute_acp_delegate` **无条件**授予可写 `WorkspaceFsHandler` 与可执行 `ManagedTerminalHandler`。实测两行都是 `spec.capabilities_hint.fs.then(...)` / `.terminal.then(...)`，`AcpCapabilitiesHint` 默认全 false（`pony-acp/src/config.rs:101-110`），`pony-acp/src/client.rs:364` 明确写着 `caps = hint ∧ handler`。

真正的缺口不是"无条件"，而是"**hint 来自启动期 spec，不随父会话 `ExecutionPolicy` 收紧**"。
**建议**：根因改写成"hint 是能力上限但未与父 policy 求交"，修法也应是 `narrow()` 而不是删掉 hint 门。

### f　可观测性归属未声明

方案改动的都是 `AGENTS.md` §3 点名的面：新增 CLI 参数（对外接口）、`load_mcp_sources` 热重载过滤（网络 IO）、`ask_dispatcher` 策略判定（后台任务行为）、工具面裁剪（模型交互面）。按常载规则必须先更新 `docs/observability.yaml` 的四维归属并跑门禁（仓库内 `scripts/observability/gate.mjs` 已接入 CI；权威器为本机 skill 的 `audit-diff.sh` / `check-declaration.sh`）。

全文零提及。
**建议**：Wave 1/2 验收各加一条 `node scripts/observability/gate.mjs` + 归属声明更新。

### g　ADR 把两个 CLI 阻塞写成 Review 的实际阻断，实测不成立

`pr-review.mjs` 实际调用是 `--permission-mode deny --output-format json --timeout-secs N -p ...`（`scripts/pr-review.mjs:421-446` 的 `buildPonycliArgs`），且 `stdio: ["ignore", stdoutFd, stderrFd]`（`:739`）。

- `main.rs:253` 的 `allow_interactive` 需要 `timeout_secs.is_none()` → 已传 `--timeout-secs` 时恒为 false，**不会卡**；
- `main.rs:2505` 的 `read_stdin_if_piped()` 在 stdin=ignore（`/dev/null`）时 `is_terminal()==false` 且读取立即 EOF，**不会死锁**。

两个都是真实缺陷（该修），但**不是 Review 阻塞的成因**；Review 的真实阻塞是 §1.2/§1.4 的审批与权限逃逸。ADR 把它们并列为同一批根因，会让人误以为"修完这两条 Review 就零阻断"，实际修完仍会 exit 6。
**建议**：ADR Problem 第 4 条降级为"CLI 入口健壮性缺陷（与 Review 阻塞无关）"，Wave 1 验收以 `turn:suspended == 0` 为唯一判据。

---

## 四、需修的细节（P2，逐条都很小）

| 位置 | 问题 | 修法 |
| :--- | :--- | :--- |
| ADR 第 16 行链接 | `../../../docs/...` 从 `.agents/notes/proposed/architecture/` 解析到 `.agents/docs/...`，**链接指向不存在路径**（`os.path.normpath` 实算） | 改 4 级 `../../../../docs/...`（同类既有 ADR `2026-12-01-infra-evolution-blueprint.md` 有同样毛病，可一并修） |
| 设计稿 §3.2.2 模块清单 | 工具名混用三层命名且含不存在项：`Patch`／`Grep`（全仓 0 命中）、`EnterPlanMode`（只在 `SessionRolePreset` 的 deny 串里出现，不是注册工具）、`ListFiles`（primitive 名，模型名是 `List`）、`Ask` 被当作第三个 primitive（实为 `ask_user`/`echo_input` 的产品别名） | 清单统一写 primitive 常量名（`TOOL_*`），并加一列"模型可见名" |
| 设计稿 §3.2.3 `RegistryMediated` | 称 `mcp_resource_read` "仅暴露 Descriptor，显式禁注册 governed handler"；实际它有 handler（`crates/pony-tools/src/tools/mod.rs:256` 的 `mcp_resource_read_deferred_handler`） | 改成"不注册 composite handler，走既有 deferred primitive handler"，与 `tool_search`（在 agent-core 侧 `tool_exec.rs:344` 拦截）区分开写 |
| 设计稿 §3.2.2 `ToolBinding::Composite` | 写"走 `register_governed_composites`"，但该函数（`dispatcher_composites.rs:731-746`）只注册 batch 与 gather_context 两个，不是通用注册器 | 改为指向 `register_composite_handler_with_authority`，并说明 authority 从哪来 |
| 设计稿 §3.3 提示词空段兜底 | `render_line_with` 对 `{{tool:...}}` 的 `resolve_model_name` 是 **panic** 路径（`prompt_contract.rs:245-253`）；方案写"绝不 panic"方向对，但没写清 `{{tool:}}` 的判定依据是 `active_primitives` 还是既有 `visible()` 闭包（`prompt_contract.rs:176`） | 明确两者统一到 `active_primitives`，并列出 `visible` 闭包的迁移点 |
| 设计稿 §2.3 存储不变量 | 只承诺"不改 storage 表与 `PendingControlRequest`/`cli-sessions` 格式"，但 `DispatchContext` 是 `#[serde(rename_all = "camelCase")]` 的**线缆结构**（`dispatcher.rs:56-58`），加 `ExecutionPolicy` 字段会改线缆键 | 明确新字段用 `#[serde(default, skip_serializing_if = ...)]` 并跑 `npm run contract:check`；若进 TS 快照需同提交更 `src/types/` |
| 设计稿 §四 Wave 1 | 自述"立即止血"，实际同时做：protocol 新类型 + 两段式策略引擎 + CLI 模式 + 子会话继承 + 删 3 处硬编码 → 五件事捆在一起，与"5 个独立可合入"自述矛盾，且单 PR 横跨 5 个 crate 还命中红线 | 拆成 1a（protocol 契约 + 归约会话）／1b（CLI 入口）／1c（子会话 narrow）；`subagent_runtime.rs:1541` 建议挪到 Wave 2（那里才有装配器配合） |
| 文档状态 | `docs/architecture/...` 头部写「状态：Final / Approved（双路独立对抗审核均已 PASS）」，而 ADR 是 `proposed`、代码零实现；"双路审核 PASS"也没有任何可机读证据 | 改「状态：Proposed（已过 N 轮自审，待人工批准）」，或按命约 2 显式标注"该结论靠 review，无机械门" |
| 缺失 | 无 backlog 账目（常载命约 5：非平凡交付须留痕），5 个 Wave 的落地本应有 record/start | Wave 1 开工时补 `backlog/log/<批次>.jsonl` |
| 缺失 | MCP 全局通道与"实例级叠加层"的边界未交代：`install_mcp_tool_channel` 仍是进程级单例（`mcp_config.rs:1209-1215` 契约），多实例（TUI + subagent + teammate）共享 | 补一句"过滤发生在投影期而非安装期，因此全局通道可保留"，否则实现者会去改全局单例 |

---

## 五、第一轮定稿前的最小修订清单（**已于 `03b9b432` 全部闭环，见 §七**）

1. **改装配算法：先按全量定 winner/exposure，再裁剪**，Wave 2 验收加子集断言（H1，最关键的机制修正）。
2. **补 `Recipe` 定义 + 5 个配方的模块对照表**（H2）。
3. **给冻结面换名字**，避免撞 `pony_protocol::tool_contract::TurnToolView`（H3）。
4. **TS1/TS2 改锚到装配器全量输出**，否则"零破坏"无证据（§三-a）。
5. **`PermissionProfile` 与 hop 预算两处双源写清迁移路径**（§三-c、§三-d）。
6. **`acp_delegate` 根因改写为"hint 未与父 policy 求交"**（§三-e）。
7. **补 observability 归属 + gate 到验收门禁**（§三-f）。
8. 修 ADR 死链、模块清单命名、`RegistryMediated` 描述（§四 表，纯文字，半小时）。

---

## 六、值得肯定的地方

- **45→47 的 Round 2 修正真的修对了**：47 在 `contract_view_tests`、TS1 冻结表、`tool_surface_singularity` 三处独立成立，且明确放弃旧口径。
- **`context.rs` 2995 行 / 3000 红线** 的余量判断准确（实测 2995），并给出"先拆 200 行再加代码"的正确顺序——把"能编过"和"过门禁"分开想。
- **拒绝 `Run(git diff*)` 前缀白名单**并给出 `sh -lc` 注入面论证（Alternatives B 落选理由）——论证质量高于普通方案。
- **拒绝让 `pony-protocol` 反向依赖 `pony-tools`**（Alternatives C），并给出 `scripts/check-crate-layering.mjs` 作为机械证据。
- **Wave 4a/4b 拆开 + 缓存窗口说明**：准确捕捉到 `pr-review.yml:373-384` 的 trusted-base 缓存键包含 `crates/pony-cli/**`，同 PR 改两边会让审核自己崩。这条是踩过坑才写得出的。
- **红线路径标注**与 `.github/redline-paths.txt` 逐条对得上，"需人工确认合并"的结论正确。

---

## 七、第二轮复审（对 `03b9b432`）：收敛结论

> 复审对象：同一分支 `03b9b432`（`docs(architecture): revise ponycli capability plan & ADR per audit review`，+261/−113，纯文档）。
> 复审日期：2026-12-16。方法同第一轮：全量重读两个文件 + 对每条修订做代码实查 + 机械核对（脚本见附录）。
> 结论：**收敛通过（有条件）** —— 第一轮 3 项硬伤、7 项结构性漏洞、13 条细节**全部实质闭环**，无需再改这些条目；本轮新发现 **4 项必修 + 3 项建议**，全部是「实施第一枪会打红」级别的口径问题，不是方向问题。修完 N1–N4 即可进入 Wave 1a。

### 7.1 第一轮清单的闭环核验

| 第一轮编号 | 修订位置 | 实查判定 |
| :--- | :--- | :--- |
| **H1** 子集重算胜者漂移 | §2 不变量 2 + §3.2 Step 1/2/3 + ADR Alternatives C | ✅ **真闭环**。改为「先全量 `builtin()` 定 winner/exposure/slot，再按模块集合过滤 descriptors，最后 `from_descriptors(recipe:<id>@v1, …)` 建快照」。实查 `from_descriptors`（`contract.rs:366-408`）**只做身份/别名/复合依赖校验，不重算 exposure 与胜者**——这正是要害，修法对。且 `headless_readonly` 不挂 `ShellModule` 时，`time_now` 保留全量态的 `Internal` exposure，不会顶替成 `Run`。 |
| **H2** `Recipe` 无定义 | §3.3.1 新增 `ModuleId` + `Recipe` 结构 + 5 配方 × 模块矩阵 | ✅ **真闭环**。矩阵与代码机械对齐（见 7.2），且 `interactive_full` 各模块 primitive 数相加**恰为 47**。 |
| **H3** `TurnToolView` 撞名 | §3.2 Step 3/5、§2 不变量 4/6、ADR 验收 2 | ✅ 改名为 `TurnCapabilitySnapshot`，并显式声明 `pony_protocol::tool_contract::TurnToolView`（`contract.rs:734-756`）语义不动；且引用了真实存在的 `TurnToolView::from_registry`（`contract.rs:743`）。 |
| §三-a TS1 锚旧壳 | §3.2 Step 2 + Wave 2 验收 1 | △ **改了但改出新矛盾**，见 N2。 |
| §三-b `RecipeExtension` 接不上 | §3.2 Step 3（`from_descriptors` + 命名空间校验） | ✅ 闭环（`snapshot_id` 写法与 `register_tool_provider` 的 `split("::")` 兼容）；命名空间细节留 N5。 |
| §三-c `PermissionProfile` 双源 | §3.1 改为 `pub type PermissionMode = PermissionProfile` 并保留全部 `FromStr` 别名 | ✅ 闭环（`headless.rs:232-276` 的 7 个别名逐一覆盖，`tool_authorization_mode()` 保留）。 |
| §三-d `--max-tool-hops` 错绑 | §3.1 `ExecutionBudget` 保留两个独立字段 | ✅ 闭环（与 `limits.rs:261` / `:291` 及 `env-vars.json:77,85` 完全对应）。 |
| §三-e `acp_delegate` 根因误判 | §1.4 改写为「受 hint 门控，但 hint 未与父 policy 求交」+ 不变量 5 | ✅ 闭环（`pony-acp/src/client.rs:364` 的 `caps = hint ∧ handler` 被正确引用）。 |
| §三-f 缺 observability | ADR §4 全局不变量 2 + Wave 1a/1b/2/4a 验收 | ✅ 已纳入（调用口径问题见 N4）。 |
| §三-g CLI 阻塞非 Review 成因 | ADR Problem 第 4 条 + §1.6 | ✅ 闭环（`pr-review.mjs:421-446` 的 `--timeout-secs` 与 `:739` 的 `stdio:["ignore",…]` 被正确引用）。 |
| 13 条 P2 | ADR 链接 3→4 级、模块清单统一 `TOOL_*`、`DeferredBuiltIn`/`Composite` 描述、`DispatchContext` 线缆兼容、Wave 1 拆 1a/1b、状态改 `Proposed`、补 backlog、MCP 投影期过滤 | ✅ **逐条核过**：4 级链接 `normpath` 后指向真实文件；模块表 47 个 `TOOL_*` 与 `tool_ids.rs`、`builtin_tools()` **三向双射零差异**；`DeferredBuiltIn` 描述的 `tools/mod.rs:256/257` 行号精确；`Composite` 已改指真实存在的 `register_composite_handler_with_authority`（`dispatcher.rs:867`）。 |

### 7.2 机械核对结果（可作为「事实引用已收敛」的证据）

```text
模块表引用 TOOL_* 常量 : 47 个
tool_ids.rs 中不存在   : 0 个
builtin_tools() 中未注册: 0 个
注册了但模块表未覆盖    : 0 个        → 三向双射成立
模块条目总数            : 48，并集去重 47（`TOOL_SUBAGENT` 在 ReadOnlySubagent 与 FullTeamOrchestration 双挂）
interactive_full 项数   : 12+2+1+5+2+1+5+2+5+12 = 47  （不挂 ReadOnlySubagent，无重复）
headless_readonly 项数  : FsRead12 + GoalTodo5 + CoreUtility5 + GitRead1 + ReadOnlySubagent1 = 24
headless_workspace_write: 44（含 FullTeam，不含 AskUser/PlanMode/ReadOnlySubagent）
readonly_auditor 项数   : FsRead12 + GitRead1 + CoreUtility5 = 18
5 个配方的默认 interaction/profile 与 SessionRolePreset 现有 denied 清单一致（background_worker 不挂编排、readonly_auditor 不挂写/执行/编排）
ADR 格式门：verify-note 1.1–1.10 全通过（exit 0）
ADR 链接：../../../../docs/architecture/… → 真实存在
```

### 7.3 本轮新发现：4 项必修（不改会让 Wave 首个 PR 直接红）

**N1（必修）矩阵里存在「挂模块但排除模块内某个 primitive」的需求，而 `Recipe.modules: &'static [ModuleId]` 表达不了**

矩阵 `headless_workspace_write` 行写的是 `FullTeamOrchestration ✓（不含 acp_delegate 写提权）`，但 §3.2 的 `FullTeamOrchestrationModule` 定义里 `TOOL_ACP_DELEGATE` 是**模块内 primitive**。模块粒度 = 全挂或全不挂，无法表达"挂模块但去掉其中一个工具"。同一问题在 `GitRead` 行也存在（`interactive_full` 标"仅内建 `GitDiff`"，靠的是扩展走 `RecipeExtension` 侧而非模块内 primitive，勉强成立；`acp_delegate` 不成立）。

**修法（二选一，都很小）**：把 `TOOL_ACP_DELEGATE` 拆成独立 `AcpDelegateModule`（推荐，语义清晰且正好可单独给 `background_worker` 收紧）；或在 `Recipe` 上加 `disabled_primitives: &'static [&'static str]` 并规定「装配期扣减、不参与 winner 计算」。

同一处还有个更隐蔽的坑：`TOOL_SUBAGENT` 同时属于 `ReadOnlySubagentModule` 与 `FullTeamOrchestrationModule`（并集 47 但条目总数 48）。现有 5 个配方恰好互斥不撞，但 `from_descriptors` 对重复 descriptor id 是**硬错**（`contract.rs:378-383`）。装配器必须显式做「模块集合两两不重复挂载」的校验，别把正确性押在矩阵手抄不出错上。

**N2（必修）Wave 2 验收 1「装配器输出 == TS1 47 项逐项含序」不成立——TS1 序与 Golden 序是两个不同的序**

实查（脚本比对）：`FROZEN_BUILTIN_SURFACE_ORDER` 锚的是 `surface_tool_definitions()`（`mcp_config.rs:1215` → `builtin_tools()`），即**定义序**，首项 `time_now`；而 `tool_surface_singularity.rs` 的 `BUILTIN_GOLDEN` 锚的是 `registry.descriptors`，即**产品 slot 序**，首项 `workspace_run_command`。两者同为 47 条但**顺序不同**（实测 `golden != ts1`）。

方案把「与 TS1 逐项含序相等」和「匹配 Golden Hash」写成同一条断言，实施时必然有一边红。

**修法**：拆成两条并写明各自对应的投影——
1. 「装配器产出的模型面 `Vec<ToolDefinition>`（按 `builtin_tools()` 定义序）== TS1 47 项，逐项含序」；
2. 「装配器产出的 `ToolRegistrySnapshot.descriptors` == `BUILTIN_GOLDEN` 47 条，逐项含序含 hash」。

**N3（必修）「装配期物理不存在」的模型面切换点在 Wave 3，但 Wave 2 验收已经断言它成立**

实查：模型拿到的工具数组来自 `turn_prep.rs:319` 的 `crate::agent::mcp_config::surface_tool_definitions()`（= `builtin_tools()` 全量 47，连 `workflow` 这种 `Internal` 桩也在里面），**与装配器产出的 snapshot 无关**。方案的 Step 5（轮初冻结 `TurnCapabilitySnapshot`、`model_tools` 透传）在 §4 的 Wave 表里落在 Wave 3；但 Wave 2 验收 2 已要求「5 个 Recipe 子集里禁用工具物理不存在」。Wave 2 合入后、Wave 3 合入前，这个断言对模型面**恒不成立**（对 dispatcher 面成立）。

**修法**：要么把 `turn_prep.rs` 的 tools 来源切到装配器成果一并放进 Wave 2（代价：Wave 2 变更面变大，但它是「物理不存在」的唯一兑现点）；要么把该断言拆成「Wave 2：dispatcher registry 不含禁用 descriptor」+「Wave 3：模型面不含禁用 Definition」，并接受 Wave 2→3 之间模型仍能看到全量面这一中间态（需在 Risks 里写明）。

**N4（必修）observability 门禁的调用口径与口令缺失，Wave 1a 一改声明就红**

`scripts/observability/gate.mjs` 的 D1 规则是：**只要 `docs/observability.yaml` 出现在变更里，最后一次实际产出声明内容的提交信息必须含 `[decl-change-approved]`**（`gate.mjs:41` `APPROVAL_TOKEN`），否则 exit 2。方案在 ADR §4 只说"同步更新声明并通过 gate"，没写口令；且本地直跑 `node scripts/observability/gate.mjs` 无 `GATE_BASE`/`GITHUB_BASE_REF` 时会回落 `HEAD~1`（`gate.mjs:61-71`），在本地验收里等于**只比对一个提交**，是假绿风险。

**修法**：验收条目写成 `GATE_BASE=origin/main node scripts/observability/gate.mjs`，并在 Wave 1a/1b/2/4a 的提交纪律里写明该 Wave 的提交信息须带 `[decl-change-approved]`。

### 7.4 本轮新发现：3 项建议（P2，可随后续 Wave 顺手收）

- **N5 `RecipeExtension` 的 descriptor 身份未定**：`validate_descriptor_identity`（`contract.rs:557-630`）强制 `Builtin → builtin:` 前缀 + provenance 必须 `builtin-tools`；`Dynamic → dynamic:`；`Mcp/Skill → 前缀再拼 source_id`，且外部源不得使用保留内建别名（`is_reserved_builtin_alias`，`contract.rs:633`）。方案只写"按 `(source_id, model_name)` 追加"，没说 `GitReadModule` 的只读扩展用哪个 `ToolDescriptorSource` 与 id 命名空间——写错会直接被 `from_descriptors` 打成 `Err`。建议在 §3.2 Step 3 补一行示例 descriptor。
- **N6 `headless_readonly` 挂 `GoalTodo` 与 ReadOnly 门禁冲突**：`TOOL_TODO_WRITE` 的 `ToolKind = Write`（`names.rs:379`），而 Stage-1 的 `ReadOnly` 闸门按 `ToolKind::Write|Execute` **或** 声明了 `WorkspaceWrite/WorkspaceExecute` scope 拦截（`governed_executor.rs:565-587`）。于是只读配方里 `TodoWrite` **挂着但永远被拒**——既是 token 浪费，也违背方案自己的「装配期消灭」原则。反过来 `create_goal`/`update_goal` 的 `ToolKind` 落在 `External`（`tool_kind_for_name` 未登记 goal 族）且 scope 为 `None`（`names.rs:541-575` 的 `_ => None`），**能过闸门**——同一 `GoalTodo` 模块内部出现「一半被拒一半放行」的不一致。建议把 `todo_write` 从只读配方的模块里拆出，或在矩阵注明该模块在 `ReadOnly` 下只挂 goal 三件。
- **N7 composite authority 仍是硬编码常量**：`governed_executor.rs:56-64,889-892` 用 `READ_ONLY_PRIMITIVES` 这个**静态 7 项**构造 `workspace_batch`/`gather_context` 的子工具授权集。装配器裁剪后若某配方的 `FsRead` 子集不含这 7 项之一，authority 会指向不存在的 child。建议改为「从当前挂载集合派生 authority」，与 `register_composite_handler_with_authority` 的注入式签名对齐。

### 7.5 复现命令（本轮新增部分）

```bash
git worktree add --detach /tmp/rev-r2 03b9b432 && cd /tmp/rev-r2

# N2：TS1 序 vs Golden 序
python3 - <<'EOF'
import re
t=open('crates/pony-agent-core/tests/tools_stop_suite/tool_surface_order_contract.rs').read()
ts1=re.findall(r'"([^"]+)"', re.search(r'FROZEN_BUILTIN_SURFACE_ORDER[^=]*=\s*&\[(.*?)\];', t, re.S).group(1))
s=open('crates/pony-agent-core/tests/tools_stop_suite/tool_surface_singularity.rs').read()
golden=re.findall(r'\("builtin:([a-z_0-9]+)"', s)
print(len(ts1), len(golden), ts1[:3], golden[:3], "same_order=", ts1==golden)
EOF

# N3：模型面来源并非装配器
sed -n '317,322p' crates/pony-agent-core/src/agent/runtime/turn_prep.rs

# N4：observability gate 的口令与 base 口径
sed -n '20,26p;41p;58,72p' scripts/observability/gate.mjs

# N5：descriptor 身份校验
sed -n '557,600p' crates/pony-protocol/src/tool_contract/contract.rs

# N6：todo_write 的 kind 与 ReadOnly 闸门
grep -n "TOOL_TODO_WRITE =>" crates/pony-protocol/src/tool_contract/names.rs
sed -n '575,590p' crates/pony-tools/src/governed_executor.rs

# N7：composite authority 硬编码
sed -n '56,66p;887,894p' crates/pony-tools/src/governed_executor.rs

cd - && git worktree remove /tmp/rev-r2
```

---

## 八、第三轮复审（对 `ad4dfd19`）：实施准入判定

> 复审对象：`ad4dfd19`（`docs(architecture): incorporate round-2 review fixes N1-N7`，+62/−43，纯文档）。
> 复审日期：2026-12-16。方法：重读两份文档全文 + 对每条修订做代码实查 + 机械复核（脚本见 8.6）。
> **判定：通过，可以实施。** 第二轮 N1–N7 全部实质闭环；本轮新发现 3 项须在对应 Wave 开工前补进文档（P1，都是「写清映射」而非「改设计」），另有 5 条 P2 文字级。

### 8.1 第二轮清单的闭环核验

| 编号 | 修订位置 | 实查判定 |
| :--- | :--- | :--- |
| **N1** 模块粒度 / 双挂 | §3.2 模块表 + §3.2 Step 2 + §3.3.1 `ModuleId::AcpDelegate` | ✅ **真闭环**。`AcpDelegateModule` 独立成行，`FullTeamOrchestrationModule` 缩为 11 项且明确「不含 `TOOL_ACP_DELEGATE`」；矩阵 `headless_workspace_write` 行的行内括号已删。机械复核：13 个模块表 + `McpOverlay` = 14 个 `ModuleId`，并集 47、条目 48（`TOOL_SUBAGENT` 双挂），**5 个配方逐一无重复**（实测 0/0/0/0/0），`interactive_full` 恰 47 项。Step 2 已加跨模块唯一性校验并点名 `contract.rs:378-383` 的 `duplicate descriptor id` 硬错。 |
| **N2** 双序 | §4 Wave 2 验收 1 (a)/(b) | ✅ **真闭环且修对了**。实查 TS1 `FROZEN_BUILTIN_SURFACE_ORDER` 是 `surface_tool_definitions()` 的 `tool.name`，即 `builtin_tools()` 定义序（首项 `time_now`）；`BUILTIN_GOLDEN` 是 `registry.descriptors` 产品槽位序（首项 `workspace_run_command`）。方案把 (a) 锚 `Vec<ToolDefinition>` 定义序、(b) 锚 `descriptors` 槽位序 + Golden Hash，两条各归其位，不再互相打架。 |
| **N3** 物理裁剪分 Wave | §4 不变量 3 + Wave 2 验收 2 / Wave 3 验收 2 + ADR Risk 3 | ✅ **真闭环**。Wave 2 只断言 Dispatcher 快照，Wave 3 断言 `TurnCapabilitySnapshot.model_tools`，中间态在 §4 与 ADR Risks 双处明示「模型输入面短期仍沿用旧全量列表」。 |
| **N4** observability 口令 | §4 不变量 2 + Wave 1a/1b/2/4a 验收 + ADR 验收 2 | ✅ 闭环。三处均写 `GATE_BASE=origin/main node scripts/observability/gate.mjs` 与 `[decl-change-approved]`；`gate.mjs:41` 的 `APPROVAL_TOKEN` 与 `:58-71` 的 `HEAD~1` 回落实测一致。 |
| **N5** `RecipeExtension` 身份 | §3.2 Step 3 | ✅ 闭环。`source = Dynamic` / `descriptor_id = "dynamic:git_read:<subcmd>"` / `source_id = "recipe-extension:git-read"` 三项与 `validate_descriptor_identity`（`contract.rs:557-630`）的命名空间规则逐条吻合；`Dynamic` 前缀要求 `dynamic:`、非 Builtin 不得用 `builtin-tools` provenance、外部源不得撞保留别名（`contract.rs:633`），全部满足。 |
| **N6** 只读挂写工具 | §3.2 `GoalModule` + `TodoModule` 拆分；矩阵 `Todo` 列 | ✅ **真闭环**。实测 `headless_readonly`（22 项）与 `readonly_auditor`（18 项）均不含 `TOOL_TODO_WRITE`/`TOOL_TODO_LIST`；`TOOL_TODO_WRITE` 的 `ToolKind::Write`（`names.rs:379`）因此不会再「挂着必被拒」。 |
| **N7** 复合 authority 静态写死 | §3.2 `ToolBinding::Composite` 注释 + Step 2 | ✅ 闭环。改为按 `active_primitives ∩ READ_ONLY_PRIMITIVES`（`governed_executor.rs:56-64`）动态派生，与 `register_composite_handler_with_authority`（`dispatcher.rs:867`）的注入式签名一致。 |

### 8.2 本轮新发现 P1：3 项，须在对应 Wave 开工前补进文档

**M1 `--permission-mode full-access` 没有配方落点（Wave 4a 会遇到）**

§3.4 只写「按 `--permission-mode` 选 `Recipe::headless_readonly` 或 `Recipe::headless_workspace_write`」，三档里 `full-access` 无对应；而 5 个配方的默认 `PermissionProfile` 只覆盖 `ReadOnly` / `WorkspaceWrite`，**没有任何配方是 `FullAccess`**。照此实施，`--permission-mode full-access` 要么被静默降级成 `workspace_write`，要么无定义行为。

现网语义（`governed_executor.rs:482`）是 `full_access` 唯一实际分支 = 允许工作区外读取；PA-167 也已在 `--help` 里声明「`workspace-write` / `full-access` 目前与不传等价，只有 `deny` 有强制分支」。

**建议**：在 §3.4 补一行映射表 —— `full-access ⇒ Recipe::headless_workspace_write + base_policy.profile = FullAccess`（模块面同 workspace-write，仅 `allows_external_read()` 放开），并在 Wave 4a 验收加「三档各自落到哪个配方」的断言。这样 `allows_external_read()` 这个新 API 才有真实调用点。

**M2 `allow_global_skill_symlink_escape` 的改动链未写，且红线标了但变更范围没列（Wave 1a/2 会遇到）**

§3.1 把 `allow_global_skill_symlink_escape` 放进 `ExecutionPolicy` 并注「收紧 `path_permission.rs:167-175`」。但实查该处只是调用点，真正的策略是 `trusted_skill_roots_with_policy`（`path_permission.rs:413-437`）里**硬编码** `push_trust_root(&mut roots, spec.dir, true)`（全局根永远 `allow_symlink_escape = true`）。要让它受策略控制，必须改这个函数的签名并穿透 3 个消费点：`skill_body.rs:104`、`path_permission.rs:493-502`、`workspace_hotloader.rs:2197`。

方案 Wave 2 的变更范围列了 `pony-tools/src/capabilities/` 等，**没有 `path_permission.rs`**，但红线命中却写了 `**/path_permission*` —— 说明作者已预判会碰它，只是没写进范围。

**建议**：Wave 2 变更范围补 `crates/pony-tools/src/path_permission.rs`、`skill_body.rs`、`workspace_hotloader.rs`，并在 §3.1 写明「`trusted_skill_roots_with_policy` 增加策略入参，3 个消费点同提交穿透」。否则实施者会以为只在 Stage-1 判一下就够，结果是字段进了结构体但没人读。

**M3 `RecipeExtension` 的「仅某些配方挂载」仍无表达手段（N1 同类问题在 `GitRead` 复发）**

矩阵 `GitRead` 行写的是 `✓ (仅内建 GitDiff)` vs `✓ (GitDiff + 只读扩展)` —— 这和第 N1 轮被判定违规的「`FullTeamOrchestration ✓（不含 acp_delegate）`」是**同一类行内特例**，只是从 `AcpDelegate` 挪到了 `GitRead` 的扩展部分。

根因在契约：`Recipe` 只有 `id` / `modules` / `base_policy`，`CapabilityModule::register(&self, assembler: &mut ToolAssembler)` **拿不到配方上下文**，模块无法「在只读配方里多注册几个扩展、在交互配方里少注册」。

**建议（二选一，都很小）**：
- 把 `register` 签名改为 `register(&self, ctx: &AssemblyContext)`，`AssemblyContext` 携带 `recipe_id` + `base_policy` + `&mut ToolAssembler`；或
- `Recipe` 加 `extensions: &'static [ExtensionId]`，装配器按此决定是否向模块索取扩展。

同时把矩阵里 `GitRead` 的括号改成独立一行（如新增 `GitReadExtensions` 模块或 `ExtensionId::GitReadOnly`），让「模块级纯挂载」这条自述在全文真正成立。

### 8.3 本轮 P2：5 条文字级，随 Wave 顺手收

| 位置 | 问题 | 修法 |
| :--- | :--- | :--- |
| §3.2 `CapabilityModule` trait | `register(&self, assembler: &mut ToolAssembler)` 用的是 `ToolAssembler`，而 §3.2-3 与 Wave 2 全篇用 `AgentAssembler`；两个名字指向同一物，`AssembledCapabilities` 只出现 1 次无定义，`PolicyHook` 出现 2 次无定义 | 统一为 `AgentAssembler`（或反向统一），给 `AssembledCapabilities` / `PolicyHook` 各补一行签名 |
| §3.2 模块表 | `McpOverlay` 是 14 个 `ModuleId` 之一、矩阵有整行，但模块表里没有对应条目（只在 Step 4 文字中） | 补一行 `McpOverlay` 条目，说明它是「投影期过滤器」而非 primitive 容器 |
| §4 Wave 1b/3/4a 验收 | `cli_acceptance.rs`、`ponycli_e2e_regression_test.rs`、`tests/prompt_tool_consistency.rs` 三处路径不对；实际分别在 `crates/pony-cli/tests/cli_suite/`、`crates/pony-agent-core/tests/tools_stop_suite/` | 写全路径 |
| §3.4 `InteractiveRepl` 映射 | REPL 归入 `NonInteractive` 后，`AcpDelegate` / `AskUser` / `PlanMode` 均不再挂载；现网 REPL 是能看到 `acp_delegate` 的（`SessionToolPolicy` 只在 role preset 下生效，CLI 不设） | 在 Wave 4a 验收里显式列「REPL 用户可见工具面变化」，避免被当成回归 bug |
| §3.2 Step 3 | `model_name` 举例 `"GitLog"` 未说明是否进 `names.rs` 的 `model_visible_tool_name_opt` 表；不进则 telemetry 会把该工具记成 `Run`（`names.rs:334` 的 `unwrap_or("Run")` 兜底） | 补一句「`RecipeExtension` 的 `model_name` 须同时登记 `model_visible_tool_name_opt`，否则 trace 记成 `Run`」 |

### 8.4 为什么判定「可以实施」

1. **机制层没有遗留错误**：H1 的胜者漂移、N2 的双序、N3 的切换点，这三条会让实施直接写错代码的问题都已根治，且修法与代码事实逐条对齐。
2. **契约层可编译**：`ExecutionPolicy` / `Recipe` / `ModuleId` / `CapabilityModule` / `ToolBinding` 四类签名齐备；`ModuleId` 14 变体与模块表一一对应；`from_descriptors` / `register_composite_handler_with_authority` / `TurnToolView::from_registry` / `validate_descriptor_identity` 全部是真实存在的 API。
3. **门禁层可执行**：每个 Wave 的验收都指向真实存在的测试文件或脚本（路径笔误不影响定位），observability 口令与 `GATE_BASE` 已写明，红线路径与 `.github/redline-paths.txt` 对得上。
4. **本轮 3 项 P1 都是「补映射」，不是「改结构」**：M1 加一张三档→配方映射表、M2 补两个文件到变更范围、M3 改一个函数签名。均可在 Wave 1a/2 的第一个 PR 内消化，不构成方案重做。

### 8.5 实施建议顺序（不改方案，只排风险）

1. **Wave 1a 先补 M1 的映射表与 M2 的改动链**（都是文档改动，与 1a 代码同 PR）。
2. Wave 1a 的核心交付（`ExecutionPolicy` + `remove host_control_available` + Stage-2 归约）本身与 M1/M2 无耦合，可先动。
3. **Wave 2 开工前落 M3 的签名决定**（`AssemblyContext` vs `Recipe.extensions`），否则 `GitReadModule` 写不下去。
4. Wave 2 与 Wave 3 之间确实存在中间态，按 ADR Risk 3 的说明接受，不要试图在 Wave 2 里顺手改 `turn_prep.rs`。

### 8.6 复现命令（本轮）

```bash
git worktree add --detach /tmp/rev3 ad4dfd19 && cd /tmp/rev3

# 8.1 N1/N6：模块表 ↔ tool_ids ↔ builtin_tools 三向双射 + 逐配方无重复
python3 - <<'EOF'
import re
s=open('docs/architecture/ponycli-composable-capability-refactoring-plan.md').read()
mods={m.group(1):re.findall(r'`(TOOL_[A-Z_]+)`',m.group(2))
      for m in re.finditer(r'`([A-Za-z]+Module)`\s*\|\s*([^|]*)\|',s)}
ids=open('crates/pony-protocol/src/tool_contract/tool_ids.rs').read()
bt=set(re.findall(r'name:\s*(TOOL_[A-Z_]+)',open('crates/pony-protocol/src/tool_contract/schema.rs').read()))
allv=[t for v in mods.values() for t in v]
print(len(allv), len(set(allv)), len(bt), sorted(bt-set(allv)), sorted(set(allv)-bt))
recipes={"interactive_full":['FsRead','FsWrite','GitRead','Shell','AskUser','PlanMode','Goal','Todo','Web','CoreUtility','FullTeamOrchestration','AcpDelegate'],
 "headless_readonly":['FsRead','GitRead','Goal','CoreUtility','ReadOnlySubagent'],
 "readonly_auditor":['FsRead','GitRead','CoreUtility']}
for r,ms in recipes.items():
    toks=[t for m in ms for t in mods[m+'Module']]
    print(r,len(toks),"dup=",len(toks)-len(set(toks)))
EOF

# 8.1 N2：两个序确实不同（所以必须拆两条断言）
python3 - <<'EOF'
import re
t=open('crates/pony-agent-core/tests/tools_stop_suite/tool_surface_order_contract.rs').read()
ts1=re.findall(r'"([^"]+)"',re.search(r'FROZEN_BUILTIN_SURFACE_ORDER[^=]*=\s*&\[(.*?)\];',t,re.S).group(1))
g=re.findall(r'\("builtin:([a-z_0-9]+)"',open('crates/pony-agent-core/tests/tools_stop_suite/tool_surface_singularity.rs').read())
print(len(ts1),len(g),ts1[0],g[0],"same=",ts1==g)
EOF

# 8.2 M1：full_access 的唯一实际分支 + 5 配方 profile 无 FullAccess
sed -n '480,486p' crates/pony-tools/src/governed_executor.rs
grep -n "默认 \`PermissionProfile\`" docs/architecture/ponycli-composable-capability-refactoring-plan.md

# 8.2 M2：策略根硬编码 true + 3 个消费点
sed -n '413,437p' crates/pony-tools/src/path_permission.rs
grep -rn "trusted_skill_roots_with_policy" crates/

# 8.2 M3：Recipe 字段与 register 签名（无配方上下文）
sed -n '/pub struct Recipe {/,/^}/p' docs/architecture/ponycli-composable-capability-refactoring-plan.md
sed -n '/pub trait CapabilityModule/,/^   }/p' docs/architecture/ponycli-composable-capability-refactoring-plan.md

# 8.3 测试文件真实路径
find . -name "cli_acceptance.rs" -o -name "prompt_tool_consistency.rs" -o -name "ponycli_e2e_regression_test.rs" | grep -v target

# ADR 门与链接
bash .agents/skills/write-adr/verify-note.sh .agents/notes/proposed/architecture/2026-12-16-ponycli-composable-capability-refactoring-plan.md
npm run adr:check

cd - && git worktree remove /tmp/rev3
```

---

## 附录：复现命令

```bash
# 在 detached worktree 上核验，避免污染工作区分支
git worktree add --detach /tmp/rev-ponycli 94a34612 && cd /tmp/rev-ponycli

# 1) 47 项三处独立成立 + TS1 冻结表条目数
grep -n "47" crates/pony-tools/src/tools/contract_view_tests.rs | head
python3 - <<'EOF'
import re
s = open('crates/pony-agent-core/tests/tools_stop_suite/tool_surface_order_contract.rs').read()
m = re.search(r'FROZEN_BUILTIN_SURFACE_ORDER[^=]*=\s*&\[(.*?)\];', s, re.S)
print(len(re.findall(r'"([^"]+)"', m.group(1))))
EOF

# 2) H1：产品名胜者/exposure 是按传入集合重算的
sed -n '271,311p' crates/pony-protocol/src/tool_contract/contract.rs
sed -n '1171,1210p' crates/pony-protocol/src/tool_contract/schema.rs   # contract_priority
sed -n '266,300p' crates/pony-protocol/src/tool_contract/names.rs      # primitive → 产品名（多对一）

# 3) H3：TurnToolView 已被占用
sed -n '734,760p' crates/pony-protocol/src/tool_contract/contract.rs

# 4) §三-c/§三-d：既有 PermissionMode 与两套 hop 预算
sed -n '232,276p' crates/pony-agent-core/src/agent/headless.rs
sed -n '261,310p' crates/pony-agent-core/src/agent/runtime/limits.rs
grep -n "MAX_TOOL_HOPS\|MAX_TOOL_FOLLOWUPS" docs/contracts/env-vars.json

# 5) §三-g：pr-review 的真实调用形态（不会卡 stdin/PTY）
sed -n '421,446p' scripts/pr-review.mjs
sed -n '736,740p' scripts/pr-review.mjs

# 6) §三-e：acp_delegate 的 caps = hint ∧ handler
sed -n '210,232p' crates/pony-agent-core/src/agent/tools_orchestration.rs
sed -n '360,366p' crates/pony-acp/src/client.rs

# 7) ADR 门禁（实跑 exit 0）
npm run adr:check

# 8) ADR 死链核算
python3 - <<'EOF'
import os
base = ".agents/notes/proposed/architecture"
t = os.path.normpath(os.path.join(base, "../../../docs/architecture/ponycli-composable-capability-refactoring-plan.md"))
print(t, os.path.exists(t))
EOF

# 收口
cd - && git worktree remove /tmp/rev-ponycli
```
