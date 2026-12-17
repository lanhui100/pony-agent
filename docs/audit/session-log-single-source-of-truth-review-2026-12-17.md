# 会话日志单轨真源与中断轮次恢复实现审核报告（PR #311，2026-12-17）

> 审阅对象：分支 `refactor/session-log-single-source-of-truth`（审阅锁定 tip `0fe55b57`，基线 `origin/main@44bff247`）→ **PR #311**。
> 交接依据：`docs/handoff/2026-12-17-session-log-single-source-of-truth-event-projection-handoff.md`。
> 审阅方式：agent team 只读对抗审查 + Lead 定点复核与真实命令 / CI 证据。多路审查因上游 provider 429/限流与 ACP 超时中断，其中 1 路轻量复核完成并确认了 `call_id` 回退不一致与交接文档遗留问题；其余路次未返回完整报告，作为本次审核缺口记录。审查期间未修改任何源码，本报告随分支留档。
> 审阅日期：2026-12-17。
>
> **结论：不通过（Request changes）。** 本地定向测试、文件大小、敏感信息与 ADR 校验均通过，但 CI 的 `verify-linux` / `verify-win` 均因 clippy 棘轮门失败（聚合 `verify` 失败）；代码面另有 `call_id` 回退口径不一致这一 P1 逻辑缺陷，`HookRecorded` 单真源替代未接线，以及交接文档未按自身要求删除。

---

## 一、阻断项（Blocker，必须修）

### 1. `call-id-fallback-mismatch`（P1：崩溃恢复与 transcript 配对错位）

- **位置**：
  - `crates/pony-agent-core/src/agent/runtime/step_events.rs:17-21`
  - `crates/pony-protocol/src/telemetry.rs:516-528`
  - `crates/pony-agent-core/src/agent/turn_flow.rs:1446-1491`
  - `crates/pony-storage/src/session/repair.rs:25,38,41,43,77-120`
- **事实**：当上游返回的 `ToolCall.call_id` 为 `None` 或空白时：
  - `serialize_tool_calls` 回退生成 `call_{index}` 写入 `AssistantMessage.tool_calls`；
  - `tool_activity_id` 回退生成 `tool-{name}`（`.` 替换为 `-`）；
  - `build_tool_event` 直接把 `activity.id` 写入 `ToolCall.call_id` / `ToolResult.call_id`。
- **后果**：
  - 正常路径下 `AssistantMessage.tool_calls[].call_id` 与随后 `ToolCall`/`ToolResult` 的 `call_id` 不一致，`provider_native_transcript` 出现 assistant `tool_call` 与 tool result ID 不匹配；
  - 崩溃恢复时 `repair.rs` 按 `(step, call_id)` 建键，已宣告的 `(step, call_{index})` 与已派发/已完成的 `(step, tool-{name})` 永远无法对齐，会同时保留真实 `ToolOutcomeUnknown` 与多余的 `ToolNotStarted` 闭合事件；
  - `call_id` 缺失是仓内明确承认的可达场景（`crates/pony-agent-core/src/agent/runtime/turn_stream.rs:32` 注释说明同一批调用可能 `call_id` 缺失）。
- **修复验收**：统一 canonical `call_id` 生成器（在事件发射与工具执行前一次性分配并写回 `ToolCall`，或让 `serialize_tool_calls` 复用 `tool_activity_id` 口径）；补 `ToolCall { call_id: None }` 的回归测试，断言 `AssistantMessage.tool_calls` 与 `ToolCall`/`ToolResult` 的 `call_id` 逐项相等。
- **最小验证**：新增单测覆盖 `call_id: None` 的流式与同步两路事件发射，并跑 `cargo test -p pony-agent-core --lib -- step_events` 与相关 `event_projection` / `repair` 测试。

### 2. `clippy-baseline-ratchet-growth`（CI `verify-linux` / `verify-win` 双红）

- **事实**：PR #311 当前 CI `verify-linux`、`verify-win` 均 exit 1；日志摘要：

  ```
  [clippy-baseline] 实测 2967 / 基线 3684　新增/恶化 10　可瘦身 171
  [clippy-baseline] FAIL：以下键是基线没有、或计数已恶化的（存量不判红，新增必红）
  + clippy::allow_attributes  crates/pony-agent-core/src/agent/runtime/step_events.rs  live 2 / base 0
  + clippy::allow_attributes_without_reason  .../step_events.rs  live 2 / base 0
  + clippy::as_conversions  crates/pony-agent-core/src/agent/runtime/turn_stream.rs  live 53 / base 51
  + clippy::cast_possible_truncation  .../turn_stream.rs  live 53 / base 51
  + clippy::as_conversions  crates/pony-storage/src/session/repair.rs  live 1 / base 0
  + clippy::as_conversions  crates/pony-storage/src/session/event_projection.rs  live 1 / base 0
  + clippy::implicit_clone  crates/pony-storage/src/session/event_projection.rs  live 1 / base 0
  + clippy::map_unwrap_or  crates/pony-storage/src/session/repair.rs  live 1 / base 0
  + clippy::map_unwrap_or  crates/pony-storage/src/session/log_migrate_v2.rs  live 1 / base 0
  + clippy::match_same_arms  crates/pony-storage/src/session/repair.rs  live 1 / base 0
  ```

- **对应代码位置与修法**：
  - `step_events.rs:39,93`：`#[allow(clippy::too_many_arguments)]`、`#[allow(dead_code)]` → 改 `#[expect(..., reason = "...")]`，或直接删除死函数（见阻断项 3）。
  - `turn_stream.rs:720,1205`：`completed_hops as u32` → `u32::try_from(completed_hops).unwrap_or(u32::MAX)`。
  - `repair.rs:248`、`event_projection.rs:413`：`i as u64` / `idx as u64` → `u64::try_from(...).unwrap_or(u64::MAX)`。
  - `event_projection.rs:159`：`result.clone().unwrap_or_default()` → `result.as_deref().unwrap_or_default().to_owned()`。
  - `repair.rs:273-278`：`.map(...).unwrap_or(0)` → `.map_or(0, |s| s.saturating_add(1))`。
  - `repair.rs:174,226`：`TurnStart | UserMessage => {}` 与 `_ => {}` 空分支重复（`match_same_arms`），合并/删除空分支。
  - `log_migrate_v2.rs:82-85`：`.map(...).unwrap_or(true)` → `.map_or(true, ...)` 或 `.is_none_or(...)`。
  - `turn_sync.rs:294,1373` 也新增了 `as u32`，本轮因基线余量未报红，建议一并改为 `try_from`，避免后续棘轮踩线。
- **修复验收**：`npm run rust:lint` exit 0；CI `verify-linux` / `verify-win` 转绿。
- **流程补充**：交接文档 §4 的本地复核命令漏了 `npm run rust:lint`，建议补入。

### 3. `hook-recorded-not-wired`（单真源替代未兑现 + 死代码）

- **位置**：`crates/pony-agent-core/src/agent/runtime/step_events.rs:93-107`（`emit_hook_recorded`）、`crates/pony-protocol/src/turn_event.rs:449`（`TurnEvent::HookRecorded`）、`crates/pony-storage/src/session/turn_commit.rs:555-564`（旧 `AppendHookRecords`）。
- **事实**：`emit_hook_recorded` 全仓无调用点，`TurnEvent::HookRecorded` 无生产发射；旧 `AppendHookRecords` 快照命令仍在生产路径使用。代码注释却宣称“单真源替代独立 AppendHookRecords”。同时 `#[allow(dead_code)]` 直接触发 clippy 失败。
- **修复验收**：二选一并保持文档一致：
  1. 接线：在 hook 轨迹产生处发射 `HookRecorded`，删除/下线旧 `AppendHookRecords` 写路径，并补事件投影断言；
  2. 降级：删除未使用事件/发射器，修正 ADR 与注释，不再声称已替代旧路径。
- **最小验证**：`rg -n "emit_hook_recorded|AppendHookRecords|HookRecorded" crates` 的调用点核对；`npm run rust:lint`。

### 4. `handoff-note-not-removed`（合入前必须删除）

- **位置**：`docs/handoff/2026-12-17-session-log-single-source-of-truth-event-projection-handoff.md:3-5,55-59`。
- **事实**：文档明确标注“阅后即焚”“合入前直接删除本文件”，但当前分支仍存在该文件。
- **修复验收**：合入前执行 `git rm docs/handoff/2026-12-17-session-log-single-source-of-truth-event-projection-handoff.md`，提交后再合并。

---

## 二、非阻断项（Non-blocker，建议修/澄清）

1. **Phase 3 迁移桥无生产调用点（交接表述与实际不符）**
   - `crates/pony-storage/src/session/log_migrate_v2.rs:17,34,152` 的 `needs_history_synthesis` / `synthesize_v2_events_from_history` / `upgrade_legacy_v1_session_state` 在 `crates/` 下除 `session/mod.rs:55-57` 的 `pub use` 与自身单测（227-360 行）外零引用。
   - 交接文档宣称 Phase 3 完成“存量历史合成与 v1 读兼容桥”，实际未接入装载/迁移路径；若为预留 API，请在交接/ADR 中明说未接线，若属交付范围则接入并补端到端测试。

2. **已披露边界建议补 backlog 与回归测试**
   - `fold_read_view.rs` 经 `merge_log_truth_into_sessions` 时 `apply_index_projection` 后未补跑投影（交接文档已列为已知边界）；
   - 无 `turn_id` 存量/压缩保留窗口尾部连续后缀匹配的固有信息缺失（交接文档已列）。

3. **测试覆盖缺口**
   - 新增 `serialize_tool_calls` 缺少 `call_id` 缺失场景测试；
   - 建议补 `HistorySquash` + 新崩溃轮次并存的恢复回归测试，以及多分支 `branch_id` 保留测试。

---

## 三、已验证通过的证据

- **本地定向测试**（`bash scripts/cargo-lane.sh test ...`，均 exit 0）：
  - `-p pony-protocol`：122 通过；
  - `-p pony-storage --lib`：通过；
  - `-p pony-agent-core --lib -- event_buffer tests_flush_dedup history_and_session`：20 通过 / 643 filtered。
- **门禁命令**：
  - `node scripts/check-file-size.mjs --baseline scripts/file-size-baseline.json` → exit 0（0 new violation）；
  - `node scripts/check-secrets.mjs` → exit 0（0 leaks）；
  - `npm run adr:check` → exit 0（verify-note + 归档封印通过）。
- **PR CI 状态**：`verify-frontend`、`release-check`、`governance`、`enforcement`、`Redline Path Check` 通过；`verify-linux` / `verify-win` 因 clippy 失败；`verify-macos` 跳过；聚合 `verify` 失败。

---

## 四、合入条件

1. 修复 `call_id` 回退口径不一致并补回归测试；
2. 修复 10 项 clippy 新增/恶化项（含 `turn_sync.rs` 同模式），`npm run rust:lint` exit 0；
3. 处理 `HookRecorded` 未接线问题（接线或删除并修正 ADR/注释）；
4. 明确 Phase 3 `log_migrate_v2` 迁移桥定位（接线或修正交接/ADR 表述）；
5. 删除交接文档；
6. CI `verify` 全绿后合入。
