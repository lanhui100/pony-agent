# Pony-Agent 基础设施演进蓝图（单机多智能体底盘 → 可演进集群底座）

> **状态**：拟议蓝图（关联决策真源：[`.agents/notes/proposed/architecture/2026-12-01-infra-evolution-blueprint.md`](../../.agents/notes/proposed/architecture/2026-12-01-infra-evolution-blueprint.md)）
> **基线日期**：2026-12-01（基于 `main` @ `59adae6e` 源码核查）
> **关联基线**：[`session-control-plane-and-audit-surface.md`](./session-control-plane-and-audit-surface.md)、[`turn-lifecycle-hooks-and-recovery.md`](./turn-lifecycle-hooks-and-recovery.md)、[`extension-points.md`](./extension-points.md)、[`2026-11-29-core-monolith-decomposition-and-state-scoping.md`](../../.agents/notes/proposed/architecture/2026-11-29-core-monolith-decomposition-and-state-scoping.md)

## 1. 定位与总体目标

本蓝图聚焦 **`pony-agent` 自身作为通用 Agent Harness 基础设施**的架构演进，不将任何单一垂直业务（如社媒矩阵运营、编码团队或客服机器人）写死在内核中；垂直业务平台与多智能体编排框架（如类 Super-agent 架构或社媒运营台）均作为**长在底座上的上层应用**，仅用于压力验证。

核心演进原则：

1. **不断裂现有产品演进路线**：完全兼容并增强现有的 **TUI（`pony`）、桌面端（Tauri + Vue 3）与正在演进的 HTTP/SSE 服务端**三条产品线，个人单机版继续保持零配置、快编译、小体积。
2. **先单机后分布式**：当前最高优先级（P0–P1）是把**单一宿主机下的真异步、高并发、权威状态与可演进存储**地基打牢；跨宿主机分布式（星型节点）与可选 WASM 规则沙箱明确列为远期按需演进（P3），当前只留干净接口、不提前背重担。
3. **双极性架构（Dual-Polarity）**：既能作为纯净受控引擎**向上植入任意语言栈的外部系统**（Rust Crate 直嵌或 HTTP/SSE / 双向 ACP 跨进程接入），也能作为独立工作台底座**向下按轻重分层承接拓展**（轻规则 Hook、中联动事件订阅、重业务 Bundle + Sidecar）。

## 2. 四大基础设施支柱与现状缺口

| 支柱维度 | 当前代码现状与核心缺口 | 蓝图目标形态 |
| :--- | :--- | :--- |
| **一、扩展性（双极性内核）** | `PluginHostProvider` 仅在测试套件接线，CLI/TUI/桌面端未启用；`pony-plugin-v1` 仅放行 `tools`（`hooks` 握手拒绝）；无插件安装/信任指纹 UI、无 Sidecar 与 UI 槽位；无生产态 HTTP/SSE 服务端。 | 向上提供标准 HTTP/SSE 控制面与双向 ACP 入口；向下打通 `pony plugin` 生产加载与信任持久化，支持按轻重挂载 Hook 滤镜、事件总线订阅与 Bundle + Sidecar（含 UI 槽位）。 |
| **二、多智能体原语与注意力治理** | `subagent_runtime.rs` 为全局 `OnceLock` 单例，并发默认 4 / 硬顶 8，超限直接报 `subagent_busy` 拒单；缺少按会话隔离的角色工具白名单与预算预设；缺“静默注入 vs 唤醒执行”双投递；事件流未按人的注意力分级。 | 提供通用底层原语而不写死团队拓扑：会话级角色权限/工具/预算隔离、带 `delivery_id` 幂等的“静默塞纸条（不唤醒模型）”与“唤醒投递”双模式信箱、事件流内置 `decision / milestone / detail` 三级分级标签。 |
| **三、单 Agent 权威运行状态** | 状态散落在 5 套枚举（`CanonicalTurnPhase`、`GraphRunPhase`、`TurnStatus`、`AskLifecycleState`、`SubagentRunStatus`）；活跃任务态仅存内存，重启易留僵尸态；`SubagentRunStatus` 仅 3 态，无法表达“挂起等审批”。 | `HostControlPlane` 暴露唯一权威 7 态快照 `AgentRuntimeState`（`Idle / Working / WaitingApproval / WaitingExternal / Cooldown / Interrupted / Failed`），附当前子动作、耗时与允许操作，配心跳租约自动识别重启中断。 |
| **四、单机并发异步与可演进存储** | `tauri_adapter.rs` 回合跑在不可抢占的 `spawn_blocking`；多处全局静态单例（见 `2026-11-29` ADR）与同步 `Mutex`；父任务取消未级联终止所有子任务树；大工具输出直接落 `session.jsonl` 且无定期快照与内存换出；高并发写 SQLite 存在锁争用风险。 | 全链路真异步 + 结构化级联取消树 + 有界优先级队列（替代直接拒单）；内存 LRU 闲置换出；大对象 Blob 分离 + 定期快照 + 冷数据压缩回收；单机走单写队列 SQLite，底层抽象 `StoragePort` 以支持未来平滑切换 PostgreSQL / 对象存储。 |

## 3. 实施优先级路线图（P0 – P3）

> **衔接既有 Backlog**：全局单例拆解已登记在 `B1795831358054`（L0 `OnceLock` 改显式 DI）与 `B1795916673642`（`pony-tools` / `pony-observability` 全局态收口），本蓝图 P0-1 直接复用并扩展覆盖 `subagent_runtime.rs`、`cooldown.rs`、`goal.rs`，不重复立项。

### P0 · 单机稳态地基（立刻做，消除并发与状态硬伤）

1. **P0-1 消除剩余进程级全局单例**（衔接 `B1795831358054` / `B1795916673642`）
   - 落点：`crates/pony-agent-core/src/agent/subagent_runtime.rs`、`crates/pony-provider/src/provider/cooldown.rs`、`crates/pony-storage/src/goal.rs`、`AppSettings`。
   - 验收：单进程内可同时装配 2 个以上独立配置、预算与冷却上下文的 `HostControlPlane`，并发测试互不串扰。
2. **P0-2 全链路真异步与级联取消树**
   - 落点：`src-tauri/src/tauri_adapter.rs`、`src-tauri/src/turn_task_registry.rs`、`crates/pony-tools/src/plugin_host/mod.rs`。
   - 验收：回合执行不再依赖不可抢占的 `spawn_blocking`；父任务取消后 1 秒内，整棵子代理与子进程树干净终止，无孤儿任务。
3. **P0-3 统一 7 态权威运行状态与心跳租约**
   - 落点：`crates/pony-protocol/`、`crates/pony-agent-core/src/agent/control_plane/`、`crates/pony-agent-core/src/agent/orchestration.rs`。
   - 验收：提供唯一 `get_agent_state(session_id)` 查询接口；子代理触发审批时准确反映 `WaitingApproval`；进程强杀重启后残留任务由租约超时自动转 `Interrupted`。

### P1 · 单机集群原语与可演进存储（紧接着做，支撑多智能体稳定协作）

4. **P1-1 有界排队队列与会话级角色权限预设**
   - 落点：`crates/pony-agent-core/src/agent/subagent_runtime.rs`、`crates/pony-tools/src/governed_executor.rs`。
   - 验收：并发超限时进入有界优先级队列等待并暴露背压指标（而非直接 `subagent_busy` 拒单）；支持按会话声明工具白名单/黑名单（如禁止后台 Worker 直接触发人工交互工具）。
5. **P1-2 双投递信箱、泛化挂起与事件三级分级**
   - 落点：`crates/pony-storage/src/ask_persistence.rs`、`crates/pony-protocol/src/turn_stream_types.rs`、`crates/pony-agent-core/`。
   - 验收：支持带 `delivery_id` 幂等的“静默注入（不唤醒模型）”与“唤醒投递”；`pending_asks` 泛化支持外部事件/子任务等待；事件流强制带 `decision / milestone / detail` 分级标签，审批事件强制携带结构化决策摘要。
6. **P1-3 `StoragePort` 抽象、SQLite 单写队列与 Blob/快照分层**
   - 落点：`crates/pony-storage/`（`log_store.rs`、`sqlite_session.rs`、`file_backend.rs`）。
   - 验收：单机 SQLite 前置单写队列批量刷盘，20 路并发高频写入零 `SQLITE_BUSY`；大附件（图片/长工具输出）独立存 Blob 仅在日志记指针；支持闲置会话内存换出与定期快照加速恢复。

### P2 · 双极性控制面与拓展生态（生态成型）

7. **P2-1 生产级 HTTP/SSE 控制面与双向 ACP Server 入口**
   - 落点：`crates/pony-agent-core/src/agent/sse_adapter.rs`、`crates/pony-acp/`、新增独立 HTTP Server 宿主 crate 或子命令。
   - 验收：Python / Node / Go 外部系统可通过 HTTP/SSE 或 ACP 创建会话、静默注信、订阅分级事件流并回传审批决定。
8. **P2-2 `pony plugin` 生产接线（Bundle + Sidecar + UI 槽位）**
   - 落点：`crates/pony-tools/src/plugin_host/`、`crates/pony-cli/`、`src-tauri/`、`src/`。
   - 验收：支持命令行安装/启停插件包（含路径 + manifest 内容哈希双重信任校验）；支持声明独立常驻 Sidecar 服务并在桌面端独立 UI 槽位安全嵌入其管理面板。

### P3 · 远期按需演进（当前仅预留接口，不提前实现）

9. **P3-1 跨宿主机星型节点（`pony node`）、PostgreSQL/S3 存储实现与可选 WASM 规则沙箱**
   - 跨宿主机：采用“单主控中心 + 反向连接边缘节点”星型拓扑，复用现有单调 `seq` 做断网按游标补发、唯一 `command_id` 防重做；绝不自研多主分布式一致性协议。
   - 存储切换：基于 P1-3 的 `StoragePort` 新增 PostgreSQL + 对象存储（MinIO/S3）实现，不改变上层代码。
   - WASM 规则沙箱：通过 Cargo Feature 默认关闭，仅在开放第三方不可信微插件时引入轻量解释器（避免默认编译引入 30MB+ JIT 体积负担）。

## 4. 架构边界守恒（防膨胀红线）

| 领域 | 必须留在 Pony-Agent 底座（通用原语） | 坚决留在上层应用/编排框架（绝不写死） |
| :--- | :--- | :--- |
| **多智能体拓扑** | 会话权限隔离、双投递信箱、有界队列、级联取消、资源锁接口 | Router/Worker 固定队形、工单（Ticket）、群聊猜意图（Eval）状态机 |
| **人机注意力交互** | 事件三级分级标签、审批请求强制附带结构化决策摘要 | 老板看板视觉样式、飞书/邮件推送频率、批量审批与渐进放权 UI |
| **长周期定时巡航** | 外部事件唤醒接口、泛化持久化挂起恢复 | 业务 Cron 规则、社媒战役编译、CTA 违禁词库、账号健康分熔断公式 |
| **存储与沙箱底层** | 干净的 `StoragePort` 与 `SandboxBackend` 端口；单机继续用 SQLite + JSONL | 从零手写 Rust 数据库替代 SQLite；默认编入重型 WASM JIT；自研多主集群一致性 |
