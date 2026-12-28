# Agent Note: TUI Studio 模式更名为 Bots 模式

Status: implemented

## Problem

TUI 的双栏多智能体视图在代码与界面里长期叫「Studio / 工坊」（`crates/pony-tui/src/tui/studio/`、`ViewMode::Studio`、文案「工坊模式」），与对外使用的「Bots」概念不一致：同一条能力在模块路径、类型名、快捷键帮助与状态提示里各有一套叫法，维护者需要在两套词汇之间来回翻译。用户明确要求把它改名为 bots 模式。

## Decision

把该模式整体更名为 **Bots 模式**（纯改名，布局与行为零变化）：

- 模块目录 `crates/pony-tui/src/tui/studio/` → `crates/pony-tui/src/tui/bots/`（`pub mod bots`，`TuiState.studio` → `TuiState.bots`）；
- 类型与常量 `StudioState` → `BotsState`、`StudioFocus` → `BotsFocus`、`StudioAgentCard` → `BotsAgentCard`、`ViewMode::Studio` → `ViewMode::Bots`、`STUDIO_*` → `BOTS_*`，以及全部 `studio_*` 函数名与测试名同步改名；
- 用户可见文案「工坊 / 工坊模式」→「Bots / Bots 模式」（含 `toggle_target_label`、Ctrl+L 帮助描述、切换提示与状态条文案）；
- 契约测试文件 `crates/pony-tui/tests/studio_composer_input_contract.rs` → `crates/pony-tui/tests/bots_composer_input_contract.rs`；
- 布局（左主理 60% / 右 Bots 网格 40%）、快捷键（Ctrl+L）、窄终端回退（`BOTS_MIN_WIDTH = 100`）与渲染行为保持不变；相关旧 bug-fix 记录（`.agents/notes/implemented/bug-fix/2026-12-20-tui-studio-agent-card-running-summary.md`、`.agents/notes/implemented/bug-fix/2026-12-21-session-history-teammate-and-subagent-backfill.md`）只记史不改写。

## Alternatives considered

- 只改界面文案、内部保留 `studio` 标识：改动最小，但代码与界面继续双轨命名，正是本次要消除的割裂。
- 引入 `bots` 作为新视图模式的同时保留 `studio` 兼容别名：为没有外部消费者的仓内 crate 留迁移负担，别名只增熵。

## Consequences

- 全仓 `studio` / 「工坊」只剩历史记录（ADR、已封存账本、`.dev-team` 过程回执）以及不相关的 `skill_invocation` 测试夹具文案，代码路径与用户可见文案统一为 Bots。
- `pony-tui` 公开模块路径变化属于破坏性改名，但该 crate 是仓内二进制 TUI，消费者随同一次提交同步更新，无外部下游。
