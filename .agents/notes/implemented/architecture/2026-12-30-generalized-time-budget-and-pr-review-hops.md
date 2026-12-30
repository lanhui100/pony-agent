# Agent Note: 泛化时间预算、人类可读时长与运行时中性耗时汇报

Status: implemented

## Problem

在 [2026-12-29-pr-review-cache-split-speed-and-json-diagnostics.md](../process/2026-12-29-pr-review-cache-split-speed-and-json-diagnostics.md) 为 `scripts/pr-review.mjs` 增加默认 `--max-tool-hops 24` 后，PR #382 实测暴露出两层根因问题：

1. **硬步数上限过低且不适配真实长任务**：跨模块变更需要读取多份文件与测试，`24` 跳硬顶直接以 `exit=5` 中断正常审核；然而单纯把步数上限写死成另一个数字仍无法适配不同复杂度的任务，且不应为 `pr-review` 单一场景向 `pony-agent` 运行时注入特化逻辑。
2. **时间预算缺少泛化表达、跨层级共享与过程可见性**：
   - CLI（`crates/pony-cli`）、ACP（`crates/pony-cli/src/acp.rs`）和 `scripts/pr-review.mjs` 仅接受纯秒数 `--timeout-secs`，可读性差且上限锁在 24h；子智能体与 Agent Team 队友缺少统一的人类可读 `timeout` 参数。
   - `ExecutionBudget` 仅有相对秒数 `timeout_secs`，没有共享绝对截止线 `deadline_unix_ms`；且 `crates/pony-agent-core/src/agent/subagent_runtime.rs` 中 `derive_child_execution_policy` 在 `request.timeout_ms == 0` 时曾误算出 `Some(1)` 秒，导致父会话与子智能体 / Agent Team 无法沿同一截止线单调传递剩余时间。
   - 当外层已设定时间预算时，运行时步边界仍沿用固定步数收敛提醒（`crates/pony-agent-core/src/agent/runtime/convergence_reminder.rs`），模型既感知不到已耗时与剩余时间，又会在时间充裕时被过早催促停止探索。

## Decision

将「时间预算」抽象为面向 CLI、子智能体与 Agent Team 统一生效的通用运行时能力，不引入任何 `pr-review` 特化分支：

1. **统一人类可读时长解析与格式化（`crates/pony-protocol/src/execution_policy.rs`）**：
   - 新增 `MAX_HUMAN_DURATION_SECS`（`30d` = `2,592,000s`）、`parse_human_duration_secs` 与 `format_human_duration_secs`，支持裸整数秒（向后兼容）及大小写不敏感的 `s`/`m`/`h`/`d` 与组合写法（如 `30m`、`2h`、`1d`、`1h30m`、`1d 2h 3m 4s`），拒绝空串、0、负数、重复单位、未知单位、溢出及超过 `30d`。
   - 为 `ExecutionBudget` 增加 `deadline_unix_ms: Option<u64>` 与纯函数 `with_anchored_deadline` / `remaining_ms_at` / `clamp_timeout_to_deadline`，并在 `ExecutionBudget::narrow` 中对 `deadline_unix_ms` 单调取小。
2. **CLI、子智能体与 Agent Team 统一接线与时间继承**：
   - `crates/pony-cli/src/lib.rs`、`crates/pony-cli/src/acp.rs` 与 `crates/pony-cli/src/entry/intercepts.rs` 新增 `--timeout <duration>`（上限对齐 `30d`），保留 `--timeout-secs <n>` 向后兼容。
   - `crates/pony-protocol/src/tool_contract/schema.rs`、`crates/pony-agent-core/src/agent/orchestration.rs` 与 `crates/pony-agent-core/src/agent/orchestration/write_scope.rs` 为 `SubagentArgs` 和 `SpawnTeammateArgs` 新增可选人类可读字段 `timeout`（子智能体 `timeout` 与非零 `timeout_ms` 互斥，fail-closed）。
   - `crates/pony-agent-core/src/agent/runtime/mod.rs` 在构建 `DispatchContext` 时为含 `timeout_secs` 的执行策略锚定 `deadline_unix_ms`，经 `ParentExecutionPolicyGuard` 自动传给子智能体与队友；`crates/pony-agent-core/src/agent/subagent_runtime.rs` 修复 `timeout_ms == 0` 误设 `Some(1)` 的缺陷，并将子任务 `await_subagent_worker_outcome` 看门狗与运行时预算共同收窄到父子共享截止线的剩余时间。
3. **步边界中性耗时汇报（复用既有 `<system-reminder>` 通道，不收起工具箱）**：
   - `crates/pony-agent-core/src/agent/runtime/convergence_reminder.rs` 新增 `TurnTimeBudgetSnapshot` 与 `maybe_inject_into_tool_results_with_time`，沿用将 `<system-reminder>` 追加到末尾 `ToolResult` 的机制（零 prompt-cache 前缀破坏、`timeBudgetStatus` 键与 `summary.text` 并存）。
   - 当本轮存在时间预算时：常规阶段每固定 8 次工具调用中性汇报「已耗时 / 总预算 / 剩余时间 / 工具调用次数」，不做任务类型假设也不催促提前收敛；进入临近超时缓冲窗（`remaining <= min(120s, total/10)`，30s 以下按 `max(1s, total/5)`）后改为每步汇报并客观告知临近截止，是否调用收尾工具完全由模型自主决策，绝不剥夺工具箱或引入第二套合成收尾，避免与外层硬超时兜底重复。
   - 未设置时间预算的轮次保持原有 `ConvergenceReminderTracker` 步数提醒逻辑不变。
4. **`scripts/pr-review.mjs` 与 `.github/workflows/pr-review.yml` 作为普通消费方升级**：
   - 移除 `scripts/pr-review.mjs` 默认 `--max-tool-hops 24`（仅在显式传入 `--max-tool-hops` 或 `PONY_REVIEW_MAX_TOOL_HOPS` 时透传），新增 `--timeout <duration>`（默认 `30m`，上限 `30d`；向 `pony` 继续透传 `--timeout-secs <secs>` 以平滑兼容主干旧二进制缓存）。
   - `.github/workflows/pr-review.yml` 改为传递 `--timeout 30m`，由 30 分钟时间预算、通用中性耗时汇报与既有死循环/连败熔断共同守护审核完成。

## Alternatives considered

1. **在 `scripts/pr-review.mjs` 中调大硬步数上限（如 48/64）或仅增加步数软预算**。否决：步数无法反映单步耗时差异（单次测试/构建与单次读文件耗时相差两个数量级），且过小的硬步数仍会误杀大型跨模块 PR；以共享时间预算作为唯一主尺度更贴合实际 SLA。
2. **在临近超时缓冲窗自动收起工具箱并注入「停止探索、总结发现」指令**。否决：运行时不应假设当前任务是只读探索；通用任务（编码、测试、团队协作收尾）在最后两分钟可能仍需写文件或发消息，且强行插入运行时合成收尾会与模型自身收尾及外层硬超时叠加造成语义重复。
3. **仅在 `scripts/pr-review.mjs` 提示词里告知 30 分钟时限，不改运行时**。否决：模型在多跳执行中无法感知实时经过的壁钟时间，也无法把父级剩余时间传递给子智能体与 Agent Team 队友；将时间预算泛化进 `ExecutionBudget` 与运行时步边界可一次惠及所有场景。

## Consequences

- 正面：CLI、ACP、子智能体与 Agent Team 共用同一套人类可读时长与共享截止线语义；定时任务获得零缓存破坏的中性时间感知，不再被 24 跳硬顶误杀，也不引入 `pr-review` 特化代码；同时修复了无超时子智能体被错误赋予 `timeout_secs: Some(1)` 的存量缺陷。
- 代价：`.github/workflows/pr-review.yml` 与 `scripts/pr-review.mjs` 命中 `.github/redline-paths.txt`，本变更合入主干需人工确认；主干旧缓存中的 `pony` 二进制尚未包含 `--timeout` 与中性耗时汇报，合入后由 `warm-pony-review-cache` 自动刷新生效（期间 `pr-review.mjs` 透传 `--timeout-secs` 保证平滑过渡）。
- 机械门禁覆盖：`cargo test -p pony-protocol execution_policy`、`cargo test -p pony-agent-core --lib convergence_reminder`、`cargo test -p pony-agent-core --lib time_budget_delegation_tests`、`cargo test -p pony-agent-core --test wave2_capabilities_and_recipes_contract`、`cargo test -p pony-cli --lib`、`npm run review:pr:selftest`、`npm run rust:lint`、`npm run rust:lint:tauri`、`npm run cargo:check:release`、`npm run size:check`、`npm run env:check`、`npm run adr:check`、`npm run backlog:gate`。
