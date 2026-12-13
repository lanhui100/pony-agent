# Agent Note: 对照 deepseek-harness (dsh) 完成 Prompt Cache 命中率源码审计与前缀稳定性自检

Status: implemented

## Problem

线上及长会话实测中 Pony Agent 的 Prompt Cache 命中率偏低，需要对照 `deepseek-harness` (`dsh`) 最新源码进行六维度逐项排查，给出有精确 `file:line` 证据的归因报告、按 ROI 排序的优化路线图，并补齐正向契约驱动的机械化前缀稳定性自检用例（不锁定已知缺陷）。

## Decision

1. 基于 `deepseek-harness@bb6cdc38` 与 `pony-agent@b55906c8` 完成六维度源码审计，产出完整归因与优化方案文档 `docs/analysis/dsh-vs-pony-prompt-cache-2026-12-13.md`，定位 3 组 P0 根因（尾部 `<system-reminder>` 未落盘导致 Turn 2 在 `User_1` 后即分叉、双套工具结果裁剪预算无条件就地重写 + 轮内软裁剪 + Anthropic 差异、Anthropic 生产路径 0 个 `cache_control` 断点）与 2 组 P1/P2 根因（`Session label` 置顶 / `memory` 置于历史前 / `delegation_pool` 每轮读盘、OpenAI 首轮与 3 处 follow-up + Responses 缺 `prompt_cache_key` / 外部 MCP 未排序 / 400 条与已知/未知窗口每轮滑窗 / `minimal_mode` `volatile` 中 `meter_line` 逐轮变化）。
2. 在 `crates/pony-agent-core/tests/runtime_suite/context_cache_red_contract.rs` 落地正向契约自检，避免“测试断言锁死缺陷”：
   - 常绿正向不变量 `prompt_cache_persisted_tail_reminder_preserves_full_turn1_prefix`：验证持久化尾部 `<system-reminder>` 后，Turn 1 全量消息 100% 为 Turn 2 的真前缀；
   - Wave 1 正向红基线（`#[ignore]`）`red_wave1_tool_result_over_8192_stays_stable_between_followup_and_transcript_prune`：基于真实 `pony_protocol::tool_pruner::prune_native_messages_in_place` 与 `PruneBudget`，待 Wave 1 统一预算后移除 `#[ignore]` 转绿；
   - Wave 3 正向红基线（`#[ignore]`）`red_wave3_cross_session_same_workspace_shares_prefix_up_to_user1`：待 Wave 3 外置 `Session label` 后移除 `#[ignore]` 转绿。

## Alternatives considered

- **直接在本 PR 内一次性修改所有 P0/P1 代码路径**：跨 `pony-provider`（Anthropic/OpenAI/Responses wire format）、`pony-protocol`（`tool_pruner`）、`pony-agent-core`（transcript 持久化、context_window、memory 注入）改动面大且相互耦合，先落地精确归因报告 + 正向自检基线，再按 Wave 1→4 拆分为独立可验证 PR，风险更可控。
- **在激活测试中用 `assert!(cross_session_common < u1_pos)` 锁定现状缺陷**：会造成后续 Wave 3 修复上线反而打红审计测试的反模式，因此改为“激活常绿正向不变量 + `#[ignore]` 正向红基线”。

## Verification

- `CARGO_INCREMENTAL=0 cargo test -p pony-agent-core --test runtime_suite context_cache_red_contract`：全部激活测试通过，2 个 Wave 1/3 正向红基线以 `#[ignore]` 清晰标注待落地目标。
