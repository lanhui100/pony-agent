# ponycli 组合式能力装配方案审阅报告（2026-12-16）

> 审阅对象：[`2026-12-16-ponycli-composable-capability-refactoring-plan`](../../.agents/notes/proposed/architecture/2026-12-16-ponycli-composable-capability-refactoring-plan.md)（ADR，Status: proposed）与其配套设计稿 [`ponycli-composable-capability-refactoring-plan.md`](../architecture/ponycli-composable-capability-refactoring-plan.md)。
> 审阅分支：`docs/ponycli-composable-capability-refactoring-plan` @ `94a34612`（基于 `f9396e54`），改动面 +245 行纯文档。
> 审阅日期：2026-12-16。全部结论均为对仓库真实文件的实查，复现命令见文末附录。
> 结论：**方向认可、事实引用准确率高（抽查 30+ 处行号/断言基本命中）；但有 3 处会直接让实施走错的机制性硬伤、7 处会让门禁"变绿但失效"的结构性漏洞，建议按 §五 清单修完再定稿。** 本报告作为该方案的审阅证据随分支留档。

---

## 一句话结论

核心动作"按配方裁剪工具面"用错了机制：`ToolRegistrySnapshot::from_builtin_definitions` 不是"照抄传入集合"，而是**按传入集合重新计算产品名胜者**——子集配方会让被裁剪掉的工具名静默顶替到别的 primitive 上（`Run` 变成读时钟、`Read` 变成分段读取器）。方案 §四 的验收只覆盖全量 47 项，抓不到这类漂移。修好这一条 + 补齐 `Recipe` 定义 + 给冻结面换名字，方案即可进入实施。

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

## 五、定稿前的最小修订清单（按性价比排序）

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
