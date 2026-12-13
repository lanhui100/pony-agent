# Harness 极简模式（Minimal Mode）分支审核 —— e345d7f0

- **被审对象**：分支 `feat/harness-minimal-mode` @ `e345d7f0`（`feat(harness): add optional minimal harness mode across core, CLI, TUI, and desktop UI`）
- **基线**：`origin/main` @ `e903bf3d`；差异 82 文件 / +1460 −84
- **审核时点**：2026-12-13 +0800
- **审核方式**：独立 worktree（`git worktree add --detach`）+ 只读巡检；机器门禁逐条实跑并记录**原生 Exit Code**；不改产品代码
- **组织方式**：Lead 定点复核 + 3 路互补 L3 视角（契约/架构、运行时逻辑、三端入口与测试质量），三者均为 fresh context
- **判定口径**：`FAIL` = 存在机器门禁非零退出或安全语义放宽；不因「人工看没问题」放行

## 1. 结论

**`FAIL`，不可合并。** 4 处硬红（其中 3 处是 CI 已在跑的门），另有 1 处未被 ADR 记录的权限闸门放宽。

> **现状（2026-12-13 第三轮，HEAD `e82c3906`）**：B1/B2/B3/B4 全部闭环，`rust:lint` 十份分册、`runtime_suite`、`npm test`、size/contract/adr/layering/observability/backlog 门全绿。剩余仅 3 处**与审核结论无关的越界改动**（详见 §7.2），不影响门禁但建议拆出。本篇 §1–§5 记录 `e345d7f0` 原始判定、§6 记 `a5c2abfa` 中间态，均保留作对比基线。

| 项 | 结果 | Exit |
|---|---|---|
| `cargo check --all-targets`（protocol/tools/core/cli/tui） | PASS | 0 |
| `cargo test -p pony-protocol -p pony-tools --lib` | PASS 541 passed | 0 |
| `cargo test -p pony-agent-core --lib` | PASS 565 passed | 0 |
| `cargo test -p pony-agent-core --test runtime_suite` | **FAIL 1 / 384 passed** | **1** |
| `cargo test -p pony-agent-core --test tools_stop_suite wave37_tool_surface` | PASS 9 passed | 0 |
| `npm run rust:lint`（core） | **FAIL 新增 1 键** | **1** |
| `npm run rust:lint:tools` | **FAIL 新增 1 键** | **1** |
| `npm run rust:lint:cli` | **FAIL 新增 1 键** | **1** |
| `npm run rust:lint:tui` | **FAIL 新增 2 键** | **1** |
| `npm run rust:lint:protocol` | PASS | 0 |
| `npm test`（vitest 全量） | **FAIL 1 / 1699 passed / 13 skipped** | **1** |
| `npm run size:check` | PASS（0 new violation） | 0 |
| `node scripts/check-crate-layering.mjs` | PASS（11 成员，0 跨层） | 0 |
| `node scripts/check-frontend-layering.mjs` | PASS（170 文件） | 0 |
| `node scripts/check-ts-contract.mjs` | PASS（TurnInput 13/13 键） | 0 |
| `npm run adr:check` | PASS（1.1–1.10 + 归档封印 121 件） | 0 |
| `npm run backlog:gate` | PASS（3 归档批次） | 0 |
| `node scripts/observability/gate.mjs` | PASS（3 收口点） | 0 |
| `audit-diff.sh --base origin/main` | PASS（82 文件 / 1460 行新增） | 0 |
| `cargo fmt --all --check` | 本次触及的 74 个 `.rs` 中 72 个不合规（仓内无 fmt 门，见 P2-5） | 0（非门） |

> **基线复验（2026-12-13，合并 `origin/main` 后）**：审核期间远端把 `origin/main` 合入本分支（`25c4033a`）。
> 在合并后的基线上复跑了 B2 与 B4 两条，**均仍然复现**：
> `cargo test -p pony-agent-core --test runtime_suite -- c9_policy` → `test result: FAILED. 0 passed; 1 failed`
> （panic 仍在 `wave61_team_activation.rs:775`）；`npx vitest run tests/settings.store.spec.ts`
> → `Tests 1 failed | 2 passed`。B1/B3 涉及的代码行在合并后逐字未变
> （`governed_executor.rs:375`、`harness_mode.rs:37/46/55`、`session_ops.rs:329`），结论不变。

## 2. 阻断项（必修）

### B1. Plan 模式写/执行闸门在 Minimal 下被整体绕过

- **位置**：`crates/pony-tools/src/governed_executor.rs:375`
- **代码**：`if is_write_or_exec && !is_exit_plan_mode && !harness_mode.is_minimal() {`
- **后果**：用户 `/plan` 锁住写与执行后，把会话切到 `minimal`，`Write`/`Edit`/`Run` 直接 `Allow`（`full_access` 下无其它闸门兜底）。同时 `turn_prep.rs` 在 minimal 下跳过 `plan_mode::commit_pending` 与 Plan 提示注入 —— 用户界面上 Plan 仍显示锁定，实际已解锁，属于**静默失效的安全承诺**。
- **证据**：本次提交自带新测试 `minimal_harness_mode_bypasses_active_plan_mode_gate`（`governed_executor.rs` 测试块）把该绕过固化为期望行为，`cargo test -p pony-tools --lib harness_mode` 绿。
- **与 ADR 的落差**：`2026-12-12-harness-minimal-mode.md` 只写「跳过 Plan 注入与 Plan 提交」，未记录「绕过 Plan 写闸门」。这是**决策未记录**，不是实现偏差。
- **最小修复**（任一，需同步 ADR）：
  1. 切 minimal 时清掉该会话 `plan_mode` active/pending，并在 TUI/CLI 显式提示「已退出 Plan 模式」；
  2. 或极简模式下拒绝 `/plan`，闸门保持生效。
  > 不建议保留现状：权限判定里关闸会把「模式选择」变成「权限提升」通道。

### B2. `c9_policy_gate_evaluated_once` 红（CI `runtime_suite` 步骤直接跑）

- **位置**：`crates/pony-agent-core/src/agent/context.rs:465`
- **事实**：重构把 `let team_policy_injected = agent_team_policy_enabled();` 改成在 `else` 分支内的 `if agent_team_policy_enabled()` 直接调用，破坏了 Wave-61 C9 不变量（函数体内单次求值 + 局部绑定，防 OnceLock 中间态撕裂）。
- **机器证据**：`cargo test -p pony-agent-core --test runtime_suite` → `test result: FAILED. 384 passed; 1 failed`，panic 信息：`C9 失败：build_layered_turn_context 内不存在 let <name> = agent_team_policy_enabled(); 形态的局部绑定`。
- **最小修复**：把求值提到分支之外恢复局部绑定；若确实要在 minimal 下免读该门控，用 `let team_policy_injected = !is_minimal && agent_team_policy_enabled();` 之类**仍然单点求值**的写法，不要内联到分支条件里。

### B3. clippy 棘轮四份表红

| 键 | 位置 | live/base |
|---|---|---|
| `clippy::redundant_closure_for_method_calls` | `crates/pony-tools/src/harness_mode.rs:37/46/55` | 3 / 0 |
| `clippy::single_match_else` | `crates/pony-tui/src/tui/runtime_bridge/session_ops.rs:329` | 1 / 0 |

- **解释**：`harness_mode.rs` 三处 `unwrap_or_else(|e| e.into_inner())` 应写 `PoisonError::into_inner`；`session_ops.rs:329` 的 `match` 是单模式 + 通配，应改 `if let`。
- **影响面**：`rust:lint`、`rust:lint:cli`、`rust:lint:tui`、`rust:lint:tools` 全 exit 1（源码同源，四份分册各自记账）。
- **最小修复**：改代码；**不要** `npm run rust:lint:update` 涨基线。

### B4. 前端 `tests/settings.store.spec.ts` 红

- **位置**：`tests/settings.store.spec.ts:46`
- **事实**：`AppSettings` 新增 `harnessMode` 后，`save_app_settings` 载荷多出一键 `harnessMode: "standard"`；该测试用逐键白名单断言（明确禁止 `objectContaining`），本次提交未同步更新 `tests/`（`git diff --stat -- tests/` 为空）。
- **机器证据**：`npm test` → `Test Files 1 failed | 190 passed`，失败 diff 显示 `+ "harnessMode": "standard"`。
- **最小修复**：在断言里补 `harnessMode: "standard"`，并最好补一条「切 minimal → 载荷带 minimal」的断言。

## 3. 非阻断项（建议同批处理）

- **P2-1 优先级解析双实现**：`crates/pony-agent-core/src/agent/minimal_mode.rs:resolve_turn_harness_mode` 与 `crates/pony-tools/src/harness_mode.rs:HarnessModeStore::resolve`（及其自由函数 `resolve_harness_mode`）是两份同语义实现，后者目前**零消费者**（`grep` 全仓仅测试引用）。前者还承担 `AppSettings` 回落，后者靠调用方传 `fallback` —— 易漂移。建议收成一份（core 保留真源，tools 只留 store）。
- **P2-2 每轮读盘**：`resolve_turn_harness_mode` 每次调用都 `AppSettingsStore::new().load_view()`（`app_settings.rs:266` → `fs::read_to_string`）。一个 turn 内 turn_prep / 压缩 / tool 调用路径各取一次，建议进程内缓存 + settings 保存时失效。
- **P2-3 测试真实性构成**：新增 `#[test]` 共 14 条（真断言集中在 `minimal_mode.rs`、`harness_mode.rs`、`minimal_prompt.rs`、tui `harness_mode_command_tests`、cli `harness_mode_cli_tests`）；另约 143 处 `harness_mode: None` 属结构性字段补全（无新断言）。**缺**一条「Standard 默认路径零变化」的显式回归断言（如：minimal 白名单之外的工具在 Standard 下仍在工具面内、prompt 层数不变）。
- **P2-4 视觉分支只测了协议层**：`minimal_mode_allowed_tools(VisionInputSupport::Supported)` 有单测，但从 `provider.supports_image_input()` → `TurnInput` → `DispatchContext` → `ToolExecutionContext` 的整条视觉链无端到端断言。
- **P2-5 格式**：本次触及的 74 个 `.rs` 里 72 个不符合 `cargo fmt`（`harness_mode: None,` 缩进错位等）。仓内无 fmt 门（main 自身 613 文件不合规），故不判红，但会持续放大后续 diff 噪声。
- **P2-6 ADR/治理同步**：
  - ADR 未记录 B1 的闸门放宽（必须补）；
  - 无 backlog 账本留痕（`git diff --name-only | grep '^backlog/'` = 0），与「非平凡交付必须留痕」的常载命约不符；
  - `docs/observability.yaml` 未更新（`gate.mjs` 通过、`audit-diff` 无越界 → 不判红），但新增了 CLI flag / TUI 斜杠命令 / 桌面设置项，建议补一行归属或写明 N-A 结构性理由。
- **P3-1** ADR 声称极简稳定提示词「~165 词 / ~230 tokens」，建议以实测 token 数据替换估算。
- **P3-2** `subagent_runtime.rs` 把子代理轮次硬钉 `Some(HarnessMode::Standard)`：语义正确（子代理不吃父级极简，避免子代理被裁到没工具），但无注释说明，容易被后人误当遗漏改成继承。

## 4. 已验证无问题的部分

- **零破坏默认**：`HarnessMode` 默认 `Standard`、`serde(default)` 全链路齐备；`TurnInput`/`TurnContext`/`AppSettings`/`AppSettingsStorage` 都有 `#[serde(default)]`，旧 settings.json 与旧线缆载荷可解析（`contract:check` 13/13 键一致）。
- **工具面交集保守**：`effective_tool_surface_policy` 与 base 取交集、保留 `denied_tools`，子代理更窄的 `allowed_tools` 不会被放宽；`ToolSurfacePolicy::is_allowed` 的 canonical/model-visible 双名匹配对 `Read`（含 read_file / read_file_segment / gather_context）解析正确。
- **双守门接线完整**：`turn_prep.rs`（裁工具面 + 跳过 MCP/Skills）+ `tool_exec.rs:check_tool_surface_policy`（执行期拒绝）都走同一 `effective_tool_surface_policy`；`DispatchContext` / `ToolExecutionContext` 两个载体都带 `harness_mode` + `vision_input_support`。
- **压缩前缀一致**：`stable_compaction_prefix(..., harness_mode)` 在自动压缩、`/compact`、溢出自救、prefix-fork 四条路径上都拿到同一 mode，不会出现「主对话 minimal、压缩请求 standard」的前缀分叉。
- **熔断放宽路径正确**：`same_tool_failure_limit_for_context` 优先用 `DispatchContext.harness_mode`，无上下文才回落会话/设置；显式 `PONY_MAX_CONSECUTIVE_SAME_TOOL_FAILURES` 覆盖仍然优先（`limits.rs:134-161`）。
- **三端入口闭合**：CLI `--harness-mode` / `--minimal` / `/mode`（`lib.rs:255-268`、`main.rs:2288`）；TUI `/mode` 写会话 store 且下一轮即生效（`build_turn_input` 带 `state.harness_mode`）；桌面 `settingsStore.harnessMode` → `TurnInput.harnessMode` 透传链完整，且 `setHarnessMode` 有保存失败回滚。
- **治理门**：size / crate-layering / frontend-layering / ts-contract / adr / backlog / observability 全通过。

## 5. 放行条件

1. B1 修复 + ADR 补记（Plan 闸门在 minimal 下的语义）；
2. B2 恢复 C9 单点求值；
3. B3 四处 clippy 键清零（改代码，不涨基线）；
4. B4 前端断言同步；
5. 复跑：`npm run rust:lint*`（5 份）、`cargo test -p pony-agent-core --test runtime_suite`、`npm test`、`npm run adr:check` 全 exit 0；
6. 建议同批补 backlog 留痕与 `docs/observability.yaml` 归属说明。
7. 合入 `origin/main` 后重新复核一次（本次已复验 B2/B4 仍红，修完需在合并后基线上全绿）。

## 6. 第二轮复验（`a5c2abfa`，2026-12-13）

- **被审对象**：`a5c2abfa fix(harness): resolve L3 audit blockers B1-B4 and P2/P3 follow-ups`（10 文件 / +274 −56）
- **基线**：`25c4033a`（已含 `origin/main`）；复验方式同 §1：独立 worktree（detached）+ 逐条实跑原生 Exit Code

### 6.1 逐条状态

| 编号 | 状态 | 机器证据 |
|---|---|---|
| B1 Plan 闸门 | **已闭环** | `governed_executor.rs:375` 去掉 `&& !harness_mode.is_minimal()`；测试反转为 `minimal_harness_mode_enforces_active_plan_mode_gate`（断言 Deny + `plan_mode_gate`）→ `cargo test -p pony-tools --lib minimal_harness_mode_enforces` = 1 passed；TUI `session_ops.rs:273` 在 minimal 下拒绝 `/plan`、`:350+` 切 minimal 时 `set_active(Exit)` 并回执（`cargo test -p pony-tui --lib harness_mode` 2 passed，含「切 minimal 必退 Plan」断言）；CLI `handle_repl_mode_command` 同步 Exit + 提示（`cargo test -p pony-cli --lib/--bins` 6 + 10 passed）；ADR 补「Plan 模式安全边界」一条 |
| B2 C9 | **已闭环** | `context.rs:455` 恢复 `let team_policy_injected = agent_team_policy_enabled();`，分支内复用 → `cargo test -p pony-agent-core --test runtime_suite` = **385 passed / 0 failed** |
| B3 clippy | **未闭环（重心换了）** | `rust:lint`、`rust:lint:tools`、`rust:lint:tui`、`rust:lint:protocol/observability/provider/storage/acp/coverage/tauri` 全 exit 0；**`rust:lint:cli` exit 1**，新键见 §6.2 |
| B4 前端断言 | **已闭环** | `tests/settings.store.spec.ts` 补 `harnessMode` 并新增「切 minimal」用例 → `npm test` = **192 文件 / 1705 passed / 13 skipped** |
| P2-1 双实现 | 部分 | core 尾调 `resolve_harness_mode`，但仍保留自带的 explicit/session 预判（同一优先级判两遍），真源仍两份 |
| P2-2 每轮读盘 | 未做 | `minimal_mode.rs:36` 仍 `AppSettingsStore::new().load_view()`，无缓存 |
| P2-3 Standard 零回归断言 | 已补 | `standard_mode_preserves_base_tool_surface_zero_regression` |
| P2-4 视觉链 | 已补（策略层） | `vision_capable_provider_enables_view_image_in_minimal_mode`（provider → `VisionInputSupport` → policy；仍未到 `DispatchContext` 端到端） |
| P2-5 格式 | 未做 | 本次触及 5 个 `.rs`（含 `context.rs` / `subagent_runtime.rs` / `main.rs` / `governed_executor.rs` / `session_ops.rs`）仍不合 `cargo fmt`（仓内无 fmt 门，不判红） |
| P2-6 治理留痕 | 未做 | 提交未含 `backlog/` 与 `docs/observability.yaml` |
| P3-1 token 估算 | 已改口 | 文档改为「82 词 / ~115 tokens」（仍是估算，未附实测） |
| P3-2 子代理注释 | 已补 | `subagent_runtime.rs` 补「子代理固定 Standard、不随父会话极简裁剪」理由 |

### 6.2 新增阻断项 B3′（本次修复引入）

- **位置**：`crates/pony-cli/src/main.rs:1711`、`:1718`
- **代码**：`let sub = argv.get(2).map(String::as_str).unwrap_or("<missing>");`
- **机器证据**：`npm run rust:lint:cli` → exit 1；`[clippy-baseline] 实测 2660 / 基线 3056　新增/恶化 1`，`+ clippy::map_unwrap_or  crates/pony-cli/src/main.rs  live 10 / base 8`
- **最小修复**：改 `argv.get(2).map_or("<missing>", String::as_str)`；**不要** `rust:lint:update` 涨基线。
- **影响**：CI `ponygo-governance` 的 `rust:lint:cli` 步骤会拦（`.github/workflows/ci.yml:157/269`）。

### 6.3 越界改动（建议拆出后再进 PR）

修复提交夹了三处与审核结论无关的 CLI 改动，属「顺手带的」而非本次审核要求：

1. `TurnEventSink for TerminalSink` 新增 `turn:tool` 打印臂（`main.rs:237`）。查证：全仓 `turn:tool_call` / `turn:tool_result` **只有消费侧**（`pony-tui/src/tui/runtime_bridge/turn_sink.rs:352/370`、`pony-cli/src/main.rs:260/272`），core 只发 `turn:tool`（`turn_stream.rs:236/387`）⇒ 旧文本模式实际打不出工具调用，这一臂是**行为变化**（文本 stdout 多出工具行），与 harness 极简模式无关，且会改 `--format text` 的既有输出。
2. `print_usage_host_services_section`（`main.rs:1001+`）：新增 serve / acp-server / plugin / node 帮助分域。
3. `run_maintenance_subcommand_if_requested`（`main.rs:1694+`）：新增 `sessions` / `config` 未知子命令的 exit 2 提示 —— §6.2 的两行 clippy 债正来自这里。

### 6.4 本轮判定

**`CHANGES_REQUIRED`（比首轮大幅收敛）。** B1/B2/B4 已闭环且证据齐全，P2-3/P2-4/P3 已补；剩余为：

1. B3′：`map_or` 改掉让 `rust:lint:cli` 转绿（唯一机器红）；
2. 越界三处拆分或说明必要性（尤其 `turn:tool` 臂的文本输出行为变化）；
3. 可选的 P2-2（读盘缓存）、P2-5（fmt）、P2-6（backlog + observability 归属）。

上述 1、2 完成后可转 `PASS`；无需再回看 B1/B2/B4。

## 7. 第三轮复验（`4d7f10be` + `e82c3906`，2026-12-13）

- **被审对象**：`4d7f10be fix(ci): sync /mode in TUI slash command contract and fix pony-cli map_unwrap_or`
  ＋ `e82c3906 fix(ci): revert unintended concurrent main.rs edit while keeping map_unwrap_or fix`
- **基线**：`a5c2abfa`；HEAD 上再跑一遍全套门禁

### 7.1 B3′ 已闭环

| 项 | 结果 |
|---|---|
| `npm run rust:lint:cli` | **PASS**（`实测 2660 / 基线 3056　新增/恶化 0`，exit 0） |
| 修法核对 | `main.rs:1711/1718` 已改为 `argv.get(2).map_or("<missing>", String::as_str)`，未涨基线 |
| `crates/pony-tui/tests/tui_suite/slash_commands_acceptance.rs` | 契约表 22 → 23 条，`/mode` 紧随 `/plan` 入表；`cargo test -p pony-tui --test tui_suite slash_commands_acceptance` = **16 passed** |

### 7.2 HEAD 上仍存在的越界改动（与审核结论无关，建议拆出）

三处均在 `crates/pony-cli/src/main.rs`，相对 `origin/main` 为**新增**（main 上计数为 0），且 `e82c3906` 的 revert 未覆盖：

1. `TerminalSink` 新增 `"turn:tool" => {...}` 打印臂（`main.rs:237`）：core 只发 `turn:tool`（`turn_stream.rs:236/387`），`turn:tool_call` / `turn:tool_result` 全仓**无发射侧**（只有 `pony-tui` 与 `pony-cli` 两处消费臂）⇒ 这是 `--format text` 输出**行为变化**（stdout 多出 ⚡/✔/✘ 工具行），与 harness 极简模式无关。
2. `print_usage_host_services_section`（`main.rs:998/1003`）：新增 serve / acp-server / plugin / node 帮助分域。
3. `sessions` / `config` 未知子命令的 exit 2 提示（`main.rs:1709-1723`）：与 `--minimal` / `/mode` 无关的 CLI 行为新增。

> 判断：这三处不是审核要求修的，也未触任何门；但按「最小必要闭包」原则应拆到独立提交（其中第 1 项会改变用户可见输出，需单独 review）。

### 7.3 其它口径修正（本轮新发现）

- **`tools_stop_suite` 有 2 条预存在红**：`tool_surface_singularity::t1_builtin_surface_identity_is_frozen`（`builtin:subagent` input_schema 指纹变了）与 `wave62_tool_cancel::c2_dispatcher_observes_turn_cancellation_token`（令牌 cancel 未 fail-closed 为 Cancelled）。**在 `origin/main` 同机复跑同样 2 红**（`worktree + --test-threads=1` 复现）⇒ 属基线既有缺陷，不计入本分支。CI 只跑 `tools_stop_suite wave37_tool_surface` 子集（9 passed），故不拦。
- **P2-5 格式仍未做**：`cargo fmt --all --check` 全仓 616 文件不合规（基线 613），分支改动文件里仍有 `context.rs` / `governed_executor.rs` / `session_ops.rs` 等；仓内无 fmt 门，不判红。
- **P2-2 / P2-6 仍未做**：`minimal_mode.rs:36` 仍每轮 `load_view()` 读盘；无 `backlog/` 留痕、`docs/observability.yaml` 未更新（`gate.mjs` exit 0，不拦）。

### 7.4 最终判定

**`PASS`（可合并）**，附 3 条建议项。依据：B1–B4 全部闭环且机器证据齐全；本分支相对 `origin/main` 的全量门禁绿：

| 门 | 结果 |
|---|---|
| `cargo check --all-targets`（protocol/tools/core/cli/tui） | PASS |
| `cargo test -p pony-agent-core --test runtime_suite` | PASS 385 / 0 |
| `cargo test -p pony-agent-core --test tools_stop_suite wave37_tool_surface` | PASS 9 / 0 |
| `cargo test -p pony-tui --test tui_suite slash_commands_acceptance` | PASS 16 / 0 |
| `npm test` | PASS 192 files / 1705 tests / 13 skipped |
| `rust:lint` + tools/cli/tui/protocol/observability/provider/storage/acp/coverage/tauri（10 份） | 全 PASS |
| `size:check` / `crate-layering` / `ts-contract` / `adr:check` / `observability gate` / `backlog:gate` | 全 PASS |

**合并前建议（非阻断）**：把 §7.2 的三处越界改动拆成独立提交（尤其第 1 项会改 `--format text` 输出）；其余 P2-2/P2-5/P2-6 可作为后续跟踪项。

> 机器回执：`.dev-team/review-harness-minimal-mode.json`（schema v2）。
