# Agent Note: 移除桌面端「观测」页面及其专属 Trace / Metrics 前端视图与 IPC 命令

Status: implemented

## Problem

桌面端长期维护独立的「观测」页面（`TelemetryPage.vue`），内含 Trace 检视（`TraceInspector.vue`、`HomeTracePanel.vue`、`TrajectoryTimeline.vue`、`TrajectoryToolbar.vue`）与 Metrics / 指标监控（`ModelMonitorPage.vue`）两大读面，以及配套的 4 个专属 Tauri IPC 命令与前端格式化/虚拟滚动/上传回执模块。随着后端 OTel → Collector → Tempo / Langfuse 链路与 PonySentry 体系成熟，桌面端内嵌重型观测读面已无保留必要，且带来高昂的组件维护与测试负担（`HomeTracePanel.vue` 与 `ModelMonitorPage.vue` 均为历史高热点大文件，亦在 [2026-12-05-frontend-tooltip-infotip-and-trace-format-dedup.md](2026-12-05-frontend-tooltip-infotip-and-trace-format-dedup.md) 中留下格式化去重与 `<TooltipProvider>` 兼容包袱）。

## Decision

整体移除桌面端「观测」页面、顶部入口按钮、Trace 与 Metrics 专属前端视图/工具/类型/测试，以及仅服务于该页面的 4 个 `src-tauri` IPC 命令，同时严格保留后台遥测上报链路与核心共用读面：

1. **移除前端观测页面与入口**：
   - `src/App.vue` 收窄 `AppPage = "home" | "config"`，移除 `workspace-observation-toggle` 入口按钮与 `<TelemetryPage>` 渲染分支。
   - 删除 10 个专属前端文件：`src/components/telemetry/TelemetryPage.vue`、`src/components/TraceInspector.vue`、`src/components/HomeTracePanel.vue`、`src/components/ModelMonitorPage.vue`、`src/components/trajectory/TrajectoryTimeline.vue`、`src/components/trajectory/TrajectoryToolbar.vue`、`src/lib/runtime/trajectory-core.ts`、`src/lib/runtime/trace-virtual-scroll.ts`、`src/lib/runtime/upload-receipt.ts`、`src/lib/telemetry/trace-format.ts`（部分取代 [2026-12-05-frontend-tooltip-infotip-and-trace-format-dedup.md](2026-12-05-frontend-tooltip-infotip-and-trace-format-dedup.md) 中第 3 项与第 4 项关于 `trace-format.ts` 和 `TelemetryPage` 的约束）。
   - 清理 `src/lib/runtime/trace.ts` 中的 `loadBuildContextObservation` 与 `src/types/runtime.ts` 中的 `ModelMonitor*` 视图类型；更新 `src/components/config/ConfigGeneralSection.vue` 编程模式描述及 `scripts/check-frontend-layering.mjs` 豁免清单。
2. **移除 4 个专属 `src-tauri` IPC 命令**：
   - 从 `src-tauri/src/commands/history.rs` 移除 `load_build_context_observation`、`load_model_monitor_summary`、`load_model_monitor_session_drilldown`。
   - 从 `src-tauri/src/commands/session.rs` 移除 `upload_session_trace`。
   - 从 `src-tauri/src/lib.rs` 的 `tauri::generate_handler![...]` 同步移除上述 4 条注册项（保持声明集合与注册集合 116 == 116 对齐）。
3. **保留边界**：
   - 保留后台 OTel / PonySentry 上报（`src/lib/telemetry.ts`、`ErrorBoundary.vue`、`docs/observability.yaml`）与设置页「全局轨迹上报」开关（`agentTraceReporting`）。
   - 保留右侧栏状态面板 `HomeStatusPanel.vue` 与 `useTraceProjection.ts` / `trace-projection.ts`（继续展示当前会话 token、上下文占比与速率）。
   - 保留 `crates/pony-agent-core` 的 `HostControlPlane` 共享查询方法与核心测试套件，以及仍被 `src/stores/runtime/catalog.ts` 消费的能力查询 IPC（`list_capability_sources`、`list_capabilities`、`inspect_capability`、`inspect_capability_source`）。

## Removed surface

删除前通过 `git grep` 核对全仓消费者，确认以下符号无其他生产面调用：

`git grep -E "TelemetryPage|TraceInspector|HomeTracePanel|ModelMonitorPage|TrajectoryTimeline|TrajectoryToolbar|trajectory-core|trace-virtual-scroll|upload-receipt|trace-format|loadBuildContextObservation|load_build_context_observation|load_model_monitor_summary|load_model_monitor_session_drilldown|upload_session_trace|workspace-observation-toggle" -- src/ src-tauri/ tests/ scripts/`

- 前端页面/组件：10 个源码文件与 9 个专属测试文件（`tests/TelemetryPage.spec.ts`、`tests/TraceInspector.spec.ts`、`tests/ModelMonitorPage.spec.ts`、`tests/trace-virtual-scroll.spec.ts`、`tests/upload-receipt.spec.ts`、`tests/unit/lib/trace-format.spec.ts`、`tests/acceptance/stage_1_trace_ui.spec.ts`、`tests/acceptance/trajectory-integration.spec.ts`、`tests/acceptance/trajectory-stage1.spec.ts`），并同步裁剪 6 个混合测试文件。
- Tauri IPC 命令：`history::load_build_context_observation`、`history::load_model_monitor_summary`、`history::load_model_monitor_session_drilldown`、`session::upload_session_trace`。
- 前端类型与 helper：`loadBuildContextObservation` 及 `ModelMonitorOverview`、`ModelMonitorDimensionRow`、`ModelMonitorToolRow`、`ModelMonitorActivityRow`、`ModelMonitorHookRow`、`ModelMonitorSessionRow`、`ModelMonitorSummaryView`、`ModelMonitorSessionDrilldownView`。

## Alternatives considered

- **方案 A：仅隐藏顶部「观测」入口按钮，保留全部组件与 IPC 代码**：落选。会遗留约数千行无可达入口的死代码、高复杂度组件与分层豁免条目，持续消耗构建、测试与重构维护成本。
- **方案 B：连同后台 OTel / PonySentry 上报、`HomeStatusPanel.vue` 及 `crates/pony-agent-core` 的 `HostControlPlane` 观测查询一并删除**：落选。后台遥测与设置页上报开关仍用于线上故障排查与集中式观测平台，右侧栏状态面板提供当前会话的实时 token / 上下文反馈，且 `pony-agent-core` 读面仍服务于核心契约测试与其他宿主。

## Consequences

- 正向：彻底清除桌面端 Trace 与 Metrics 视图及 4 条不再使用的 Tauri IPC 命令；`scripts/check-frontend-layering.mjs` 豁免清单移除 2 个大组件；前端构建、全量单测（191 个测试文件、1729 例）与覆盖率/UI 护栏、文件体积门禁、TS 契约门禁与可观测性门禁全绿。
- 约束：桌面端不再提供本地可视化 Trace 时间线或模型指标聚合页，深度 trace 排查统一通过外部 Langfuse / Tempo / OTel 平台或 CLI/日志完成。

## Reintroduction conditions

满足以下任一可判定条件时，方可评估在桌面端重新引入本地观测读面：

1. 出现明确的产品级离线/私有部署场景，目标用户无法接入外部 OTel / Langfuse / Tempo 平台，且 CLI 与本地日志不足以完成排障；
2. 需要为桌面端新增面向终端用户的成本或配额账单视图，此时应基于 `crates/pony-agent-core` 既有 `HostControlPlane` 聚合接口按独立只读 Store 重新设计，而非直接恢复已删除的直连 IPC 大组件。
