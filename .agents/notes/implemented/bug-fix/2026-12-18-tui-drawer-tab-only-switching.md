# Agent Note: Ctrl+T 任务抽屉切页签收敛为仅 Tab/Shift+Tab（裸 ←/→ 归还 Composer）

Status: implemented

## Problem

Ctrl+T 任务抽屉是**非模态**覆盖层：打开时用户仍可在输入框里继续打字。旧实现（见
`implemented/bug-fix/2026-11-22-tui-task-drawer-visibility.md` 决策 1）把裸 `←/→` 绑成
`prev_tab/next_tab`，于是抽屉开着时在输入框里按 `←/→` 移动光标会被抽屉吞掉——**切页签而不是移光标**，
打字改字的行为与直觉相反。抽屉已有 `Tab/BackTab` 切页签，`←/→` 属于可选冗余键位。

## Decision

1. **切页签只认 `Tab`（正向）与 `BackTab` / `Shift+Tab`（反向）**：`Tab+SHIFT` 作为 `BackTab` 的别名
   （Kitty 协议下 `Shift+Tab` 可能上报为 `Tab+SHIFT`）；裸 `←/→` 不再归抽屉，落到 Composer 执行
   `move_cursor_left()` / `move_cursor_right()`（`crates/pony-tui/src/tui/event_loop/mod.rs`）。
2. **唯一判据抽出为纯函数**
   `task_center_key_action(key: &KeyEvent, focus: TaskCenterArrowFocus) -> Option<TaskCenterKeyAction>`：
   事件循环与回归测试共用同一个函数，测试断言的就是生产实际走的路由（不再有 `#[cfg(test)]` 影子判定）。
   `focus` 取 `TaskCenterArrowFocus::{List, Scroll}`（有可选行且输入框为空 ⇒ `List`，否则 `Scroll`），
   避免新增 bool 函数入参（`.meta/lints/clippy.toml` 的 `max-fn-params-bools = 0`）。
   修饰键边界不变：`↑/↓` 只认裸键（`Ctrl+↑` 返回主会话、`Ctrl+←/→` 切子会话仍穿透抽屉）。
3. **提示文案同步**：抽屉页签栏提示「Tab 切页签 · ↑↓ 滚动 · Esc 关闭」，快捷键帮助同口径；测试断言
   两处都不得再出现「←→」，防止旧文案回流。
4. 抽屉的其它键位（`Esc` 关闭、`↑↓` 移行/滚动、`PgUp/PgDn`、`Ctrl+K`/`Enter`/`x`）行为不变。

## Related

- 被部分取代的旧条：`implemented/bug-fix/2026-11-22-tui-task-drawer-visibility.md`（决策 1 的裸 `←/→` 切页签）
- 抽屉形态：`implemented/architecture/2026-11-17-tui-task-visibility-bottom-drawer.md`

## Alternatives considered

- **保留 `←/→` 但仅在输入框为空时归抽屉**：仍会与「抽屉开着时输入框为空但用户准备移光标/选区」冲突，
  而且多一条隐式状态分支；`Tab` 已覆盖同一功能，冗余键位收益为零，故不选。
- **把抽屉改成模态（吞掉所有按键，先关抽屉才能打字）**：破坏「流式期也可边看抽屉边输入」的既有交互
  （旧条决策与测试均锁定非模态），成本高且与诉求无关，故不选。
- **只删代码不改提示文案**：用户会继续按提示按 `←/→` 却看到光标移动，属假提示，故文案与测试同批收口。
