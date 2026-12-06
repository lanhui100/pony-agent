# Agent Note: 净化 L0 `pony-protocol` 与 `pony-tools`：移除 9 处 `OnceLock` 服务定位器与 `ensure_runtime_bridges()`

Status: implemented

## Context

`B1795831358054`（批复方案见原 `proposed/architecture/2026-11-28-protocol-decouple-and-bridge-inversion.md`）的子批 1 与子批 3（库级 `MiMalloc` 下移）已落地，但 L0 `pony-protocol` 与 L3 `pony-tools` 仍残留 9 处全局 `OnceLock` 反向服务定位器及 L5 惰性桥接入口：

1. `crates/pony-protocol/src/host_hooks.rs`：`GIT_IDENTITY_ENV_PROVIDER`、`SUBAGENT_WIRED_PROBE`；
2. `crates/pony-protocol/src/turn_flow_registry.rs`：`EVENT_PERSIST_REGISTRY`、`EVENT_PERSIST_TEST_SINKS`、`SESSION_EVENT_PERSIST_BINDINGS`、`EVENT_FLUSH_REGISTRY`、`SESSION_EVENT_FLUSH_BINDINGS`、`EXTERNAL_TURN_EVENT_EMITTER`；
3. `crates/pony-tools/src/tools/mod.rs`：`ORCHESTRATION_BRIDGE`；
4. `crates/pony-agent-core/src/agent/mod.rs`：`ensure_runtime_bridges()`（6 处惰性注册调用）。

任何绕过这 6 处入口的调用方或单元测试都会静默退化为空实现，且 L2/L3/L4 隐式反向依赖 L0 全局状态。

## Decision

全面按显式构造期 DI 反转所有跨层桥接，彻底净化 L0 `pony-protocol` 并删除 `ensure_runtime_bridges()`：

1. **L0 `pony-protocol` 零服务定位器**：删除 `crates/pony-protocol/src/host_hooks.rs` 与 `crates/pony-protocol/src/turn_flow_registry.rs`，在 `turn_stream_types.rs` 仅保留纯函数类型别名 `EventPersistFn` 与 `EventFlushFn`。
2. **L2 `pony-storage` 显式实例注入**：`SessionStore` 新增 `event_persist` / `event_flush` 实例字段与 `set_event_channels` / `set_event_persist` / `set_event_flush`；`store.rs` 4 处事件发射与 `turn_commit.rs` flush 全部走本实例通道。`HostControlPlaneBuilder` 通过 `Weak<RwLock<SessionStore>>`（防 `Arc` 循环引用）构建闭包并显式注入其持有的 `SessionStore`。
3. **L2 `pony-provider` 线程上下文显式发射器**：`RetryEventContext` 新增 `emitter: Option<Arc<EventPersistFn>>` 与 `install_retry_event_context_with_emitter`，`retry.rs` 不再读写全局注册表；`pony-agent-core/src/agent/runtime/mod.rs` 显式传入 `dispatch_event_persist`。
4. **L3 `pony-tools` 消除 `ORCHESTRATION_BRIDGE` 与 `host_hooks`**：删除全局 `ORCHESTRATION_BRIDGE` 与 `subagent_runtime_wired()` 转发壳；`ToolRouter` 新增 `orchestration_bridge` 与 `git_identity_provider` 显式 DI 字段及 builder；`jobs.rs` 新增 `job_start_scoped_with_env` 接收附加环境变量；`system_prompt_template.rs` 移除 `team_policy_injected()` 反向依赖，由 `agent/context.rs` 直接复用唯一真源 `agent::tools::subagent_runtime_wired()`。
5. **L4 `pony-acp` 消除 `EXTERNAL_TURN_EVENT_EMITTER`**：`ParentTurnRef` 新增 `emitter: Option<ExternalTurnEventEmitterFn>` 字段，由 `pony-agent-core/src/agent/tools_orchestration.rs` 构造时显式注入 `turn_flow::emit_external_turn_event`。
6. **L5 `pony-agent-core` 删除 `ensure_runtime_bridges()`**：移除 `ensure_runtime_bridges()` 及其全部 6 处调用；`agent/tools/mod.rs` 直接定义唯一真源 `subagent_runtime_wired()` 并在 `ToolRouter::new/with_workspace_root` 中注入编排桥与 git 身份提供器；L5 测试与事件通道注册表收敛到 `agent/turn_flow_registry.rs`（含迁移后的互斥锁中毒自愈单测）。

## Alternatives considered

- **保留 `OnceLock` 仅将未注册路径改为 panic**：落选——无法消除 L0/L3 全局可变状态及多控制面实例间隐式串话。
- **把 `SessionStore` 闭包用强引用 `Arc<RwLock<SessionStore>>` 注入回 `SessionStore`**：落选——会造成 `SessionStore -> event_persist -> Arc<RwLock<SessionStore>>` 引用环导致内存泄漏，改用 `Weak<RwLock<SessionStore>>` 在构造期即杜绝环引用。

## Consequences

- 正向：L0 `pony-protocol` 与 L3 `pony-tools` 彻底零全局 `OnceLock` 服务定位器，`ensure_runtime_bridges()` 退场；`SessionStore` 与 `RetryEventContext` 具备完整实例级/作用域级隔离。
- 约束：`pony-protocol` 仍保留 `dirs`（供 `sqlite_paths`/`workspace_types`/`model_preferences` 跨平台路径解析），属于只读路径契约而非可变服务定位器；若后续需无 OS 路径纯协议子集可独立拆分。
