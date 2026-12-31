# Agent Note: 前端 Tooltip 死类名清理、InfoTip 监听收敛与 Trace 格式化去重（B1795831359003 二档收口）

Status: implemented

> **部分取代注记（2026-12-30）**：本记录第 3 项（`src/lib/telemetry/trace-format.ts`）与第 4 项中关于 `TelemetryPage` 的约束，已随桌面端观测页面整体移除由 [2026-12-30-remove-desktop-observability-page.md](2026-12-30-remove-desktop-observability-page.md) 部分取代；第 1 项（`Tooltip.vue`）、第 2 项（`InfoTip.vue`）及 `HomeSessionSidebar` / `QueuedMessagesBubble` 的 `<TooltipProvider>` 约定继续有效。

## Context

`B1795831359003` 一档已完成 `AskPanel.vue`、`src/lib/event-bus.ts` 死代码删除与断言迁移。二档聚焦以下剩余结构性重复与泄漏：

1. `src/components/ui/Tooltip.vue` 残留未安装插件 `tailwindcss-animate` 的死类名（`animate-in`、`fade-in-0`、`zoom-in-95`、`slide-in-from-*`）；
2. `src/components/InfoTip.vue` 在每个实例 setup 时即无条件向 `window` 注册 `resize` 与 `scroll`（capture）全局监听器，即使气泡从未打开也会在多实例页（如 `ProviderConfigPage.vue` 的 7 处实例）常驻空转；
3. `src/components/HomeTracePanel.vue` 与 `src/components/ModelMonitorPage.vue` 拷贝了 7 个同构格式化与权限标签函数（`formatInteger`、`formatDurationMs`、`permissionScopeLabel`、`approvalLabel`、`permissionSourceLabel`、`capabilityFailureLabel`、`toolDisplayLabel`）；
4. `PermissionElevationCard.vue`（唯一调 `authorize_path`）与 `src/lib/runtime/acp-api.ts`（唯一调 `acp_delegate_*`）对应的后端 IPC 命令仍在 `src-tauri/tests/tauri_command_surface.rs` 冻结清单中，按一档裁决予以保留，避免制造无前端入口的孤立后端命令。

## Decision

1. **清理 `Tooltip.vue` 死类名**：移除未安装的 `tailwindcss-animate` 类名，改用原生 Tailwind 过渡类名 `transition-opacity duration-150`。
2. **修复 `InfoTip.vue` 全局监听泄漏**：将 `window` 的 `resize` / `scroll` 监听改为按需挂载——仅在 `openTip()` 打开气泡时注册，在 `closeTip()` 关闭及 `onBeforeUnmount()` 卸载时立即解绑，消除闭合态常驻全局监听。
3. **抽取共享格式化工具 `src/lib/telemetry/trace-format.ts`**：统一承载 `formatInteger`、`formatDurationMs`、`permissionScopeLabel`、`approvalLabel`、`permissionSourceLabel`、`capabilityFailureLabel`、`toolDisplayLabel`（通过可选 `emptyFallback` 参数精确保持 `HomeTracePanel.vue` 与 `ModelMonitorPage.vue` 的既有空值展示语义），并补齐 `tests/unit/lib/trace-format.spec.ts` 单测。
4. **保留 `HomeSessionSidebar` / `QueuedMessagesBubble` / `TelemetryPage` 内建 `<TooltipProvider>`**：核查确认三个组件在 Vitest 套件中被独立 `mount()`（不经 `App.vue`），Reka-UI `TooltipRoot` 强依赖祖先 `<TooltipProvider>`，故保留以避免破坏独立组件单测。

## Alternatives considered

- **删除 `PermissionElevationCard.vue` 与 `acp-api.ts`**：落选——对应 Rust IPC 命令仍在 `src-tauri/tests/tauri_command_surface.rs` 冻结契约内，擅自删前端封装会破坏前后端命令面对齐。
- **直接删除组件内 3 处 `<TooltipProvider>`**：落选——会导致独立挂载的 Vitest 组件单测报错，收益低于改造成本。

## Consequences

- 正向：消除 `HomeTracePanel.vue` 与 `ModelMonitorPage.vue` 间 ~100 行重复代码；消除 `InfoTip.vue` 闭合态全局 `window` 监听；移除 `Tooltip.vue` 无效插件类名。
- 约束：后续新增 Trace / 监控格式化函数统一落入 `src/lib/telemetry/trace-format.ts`，禁止在视图组件内复制粘贴。

## Reintroduction conditions

- 仅当仓库正式安装 `tailwindcss-animate` 并通过视觉规范评审时，才允许在 `Tooltip.vue` 中重新引入 `animate-in` / `slide-in-from-*` 类名。
- 仅当 `HomeTracePanel.vue` 与 `ModelMonitorPage.vue` 在某项格式化逻辑上出现不可由参数表达的结构性分叉时，才允许为对应字段拆出独立格式化函数，禁止复制整块逻辑。
