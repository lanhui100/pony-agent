# Agent Note: P2-2 `pony plugin` 生产接线（PluginHostProvider 装载、Sidecar 生命周期与桌面沙箱 UI 槽位）

Status: implemented

## Context

`B1796122744899`（`docs/architecture/infra-evolution-blueprint.md` §3 P2-2）此前已落地 `PluginRegistry`（`bundle.rs` 路径 + SHA-256 双重信任校验）、`ponycli plugin` 命令行与 Tauri 只读查询命令（`list_installed_plugins` / `list_plugin_ui_slots`），但尚未完成最后三段生产接线：

1. `PluginHostProvider` 仅在测试套件中注册，CLI / TUI / Desktop 宿主未在启动时自动装载已启用且受信任的本地插件；
2. 插件声明的 `sidecar`（`PluginSidecarSpec`）缺少进程生命周期管理器（受控环境变量、独立进程组与宿主退出回收）；
3. 桌面端尚无消费 `list_plugin_ui_slots` 的沙箱 `<iframe>` UI 槽位渲染组件。

## Decision

1. **生产装载器与 Sidecar 生命周期管理（`crates/pony-tools/src/plugin_host/loader.rs`）**：
   - 新增 `load_trusted_plugins(registry, dispatcher, sidecars, workspace_root) -> Result<PluginLoadReport, String>`：仅对 `enabled == true` 且 `registry.verify_plugin()` 返回 `trusted == true` 的插件执行装载（篡改/未信任插件 fail-closed 记入 `report.skipped` 且绝不 spawn）；
   - 工具插件经 `PluginSupervisor::spawn` → `initialize()` → `PluginHostProvider` → `GovernedDispatcher::register_tool_provider` 接入唯一治理通道（ADR 0065）；
   - 新增 `PluginSidecarManager`：严格校验 `sidecar.command` 为不越界 `canonical_root` 的相对路径，执行 `env_clear()` + `ENV_ALLOWLIST` + 独立 Unix 进程组（`process_group(0)`），并在 `stop_plugin` / `stop_all` / `Drop` 时按进程组终止并回收，防止孤儿进程。
2. **三端生产宿主接线**：
   - `HostControlPlaneBuilder` 新增 `with_local_plugins()`（默认 `false` 保持全部既有单测与宿主机 `~/.pony-agent/plugins` 隔离），`HostControlPlane` 持有 `Arc<PluginSidecarManager>` 并提供 `load_trusted_plugins_from` / `list_running_plugin_sidecars` / `stop_plugin_sidecar`；
   - 在 TUI（`crates/pony-tui/src/tui/runtime_bridge/bootstrap.rs`）、Desktop（`src-tauri/src/lib.rs`）与 CLI（`crates/pony-cli/src/main.rs`、`crates/pony-cli/src/serve_cli.rs`）统一启用 `.with_local_plugins()`（fail-soft：无插件或注册表不存在时不阻断启动）。
3. **桌面端沙箱 UI 槽位组件（`src/stores/plugins.ts` + `src/components/plugins/PluginUiSlotPanel.vue` + `src/lib/plugins/slot-security.ts`）**：
   - 由 `usePluginStore`（`src/stores/plugins.ts`）封装 `safeInvoke("list_plugin_ui_slots")` 满足前端分层约束，组件消费 Store 状态；对 `entryUrl` 执行 fail-closed 校验（仅允许 loopback HTTP 或无凭据 HTTPS，拒绝 `javascript:`/`file:`/`data:`/非回环 HTTP），对 `iframe` `sandbox` 属性强制剥离 `allow-same-origin`、`allow-top-navigation*` 与 `allow-popups-to-escape-sandbox`。

## Alternatives considered

- **在 `HostControlPlaneBuilder::new()` 中默认扫描 `~/.pony-agent/plugins`**：落选——会污染无隔离的单元测试并引入宿主机本地状态依赖。改为显式 `.with_local_plugins()` 仅在三端生产入口启用，保持测试隔离与生产全覆盖。
- **直接信任 `bundle.json` 中的 `sandboxPolicy` 原样透传给 `<iframe>`**：落选——恶意或配置失误的插件若声明 `allow-same-origin` 会突破 iframe 隔离边界，必须在渲染层二次消毒。

## Consequences

- 正向：`infra-evolution-blueprint` 全部 P0/P1/P2 项完整收口；CLI/TUI/Desktop 均具备受信任插件生产装载、Sidecar 进程组托管与桌面沙箱 UI 槽位渲染能力。
- 约束：任何新插件必须先经 `ponycli plugin install` 建立路径 + SHA-256 信任锚点，修改 `plugin.json`/`bundle.json` 或可执行文件后自动 fail-closed 拒绝加载。
