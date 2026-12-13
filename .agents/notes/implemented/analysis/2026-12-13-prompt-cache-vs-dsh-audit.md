# Agent Note: 对照 deepseek-harness (dsh) 完成 Prompt Cache 命中率源码审计与前缀稳定性自检

Status: implemented

## Problem

线上及长会话实测中 Pony Agent 的 Prompt Cache 命中率偏低，需要对照 `deepseek-harness` (`dsh`) 最新源码进行六维度逐项排查，给出有精确 `file:line` 证据的归因报告、按 ROI 排序的优化路线图，并补齐机械化前缀稳定性自检用例。

## Decision

1. 基于 `deepseek-harness@bb6cdc38` 与 `pony-agent@436d5374` 完成六维度源码审计，产出完整归因与优化方案文档 `docs/analysis/dsh-vs-pony-prompt-cache-2026-12-13.md`，定位 3 项 P0 根因（尾部 `<system-reminder>` 未落盘导致 Turn 2 在 `User_1` 后即分叉、双套工具结果裁剪预算无条件就地重写、Anthropic 生产路径 0 个 `cache_control` 断点）与 2 项 P1/P2 根因（`Session label` 置顶与 `memory` 置于历史前、缺失 `prompt_cache_key` / 外部 MCP 未排序 / 未知窗口每轮滑窗）。
2. 在 `crates/pony-agent-core/tests/runtime_suite/context_cache_red_contract.rs` 新增 `prompt_cache_prefix_divergence_audit_self_check`，以机械化测试固化：
   - 尾部 `<system-reminder>` 落盘 vs 丢弃对 Turn 1→Turn 2 前缀公共长度的精确字节对比；
   - 同工作区跨会话请求因 `Session label` 位于 `semistable` 头部产生的分叉点定位。

## Alternatives considered

- **直接在本 PR 内一次性修改所有 5 项 P0/P1 代码路径**：跨 `pony-provider`（Anthropic/OpenAI/Responses wire format）、`pony-agent-core`（transcript 持久化、tool_pruner、context_window、memory 注入）改动面大且相互耦合，按任务要求先落地完整源码归因报告 + 机械自检基线，再按 Wave 1→4 拆分为独立可验证 PR，风险更可控。
- **仅产出 Markdown 报告不补机械自检**：无法防止后续改动掩盖已知分叉点，也缺少可直接 `cargo test` 复现的量化基准，因此同步补充了 `prompt_cache_prefix_divergence_audit_self_check`。

## Verification

- `CARGO_INCREMENTAL=0 cargo test -p pony-agent-core --test runtime_suite context_cache_red_contract`：全部通过（含新增 `prompt_cache_prefix_divergence_audit_self_check`）。
