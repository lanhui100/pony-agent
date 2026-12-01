# Agent Note: Pony-Agent 多智能体基础设施演进蓝图与边界决策（双极性内核、权威状态与可演进存储）

Status: proposed

## Problem

`pony-agent` 当前已具备较稳固的单体 Agent 能力（`HostControlPlane` 与 Tauri 解耦、`session.jsonl` 事件溯源、`pending_asks` 跨进程 CAS 挂起恢复、OTel/PonySentry 观测）。但面向未来在其上生长出大规模复杂任务的多智能体编排框架（如类 Super-agent 总管/专员模式、社媒矩阵运营平台或其他创新集群架构），源码核查暴露出四类基础设施级短板：

1. **单机并发与异步底盘尚未彻底稳固**：`src-tauri/src/tauri_adapter.rs` 将回合执行放入不可抢占的 `spawn_blocking`；`subagent_runtime.rs` 为进程级 `OnceLock` 全局单例且硬限并发上限（默认 4 / 硬顶 8），超限直接报 `subagent_busy` 拒单而无排队队列；父任务取消缺乏跨子代理与子进程的级联取消树。
2. **单 Agent 运行状态碎片化且缺少租约**：状态分散在 `CanonicalTurnPhase`、`GraphRunPhase`、`TurnStatus`、`AskLifecycleState`、`SubagentRunStatus` 五套枚举中；活跃态仅存内存，重启易残留僵尸状态；`SubagentRunStatus` 仅 3 态，无法表达“挂起等人工审批”。
3. **缺少多智能体协作与注意力治理的底层原语**：缺乏按会话隔离的工具白名单/角色预设、缺乏带幂等单号的“静默注入（不唤醒模型）vs 唤醒投递”双模式信箱、事件流缺少面向人类注意力的分级标签。
4. **扩展面与存储演进边界未收口**：`PluginHostProvider` 仅在测试套件中接线，尚无生产插件安装、Sidecar 与 UI 槽位契约；高并发写 SQLite 存在单写者争锁风险，大附件直接落 `session.jsonl` 且缺乏快照与冷热回收；同时尚未明确底座与上层应用（以及远期分布式/WASM）的演进边界，新会话续作极易跑偏或过度设计。

## Proposal

按「先夯实单机内功、再开放双极性控制面、远期能力仅留接口」的四阶段优先级推进（完整架构图与细项见 [`docs/architecture/infra-evolution-blueprint.md`](../../../docs/architecture/infra-evolution-blueprint.md)）：

1. **P0（单机稳态地基）**：
   - 衔接既有 `2026-11-29-core-monolith-decomposition-and-state-scoping.md`（`B1795831358054` / `B1795916673642`），补齐 `subagent_runtime.rs`、`cooldown.rs`、`goal.rs` 的实例作用域化，消除进程级全局单例；
   - 推进全链路真异步与结构化级联取消树，解除对不可抢占 `spawn_blocking` 的依赖；
   - 在 `HostControlPlane` 收敛唯一的 7 态权威运行状态快照 `AgentRuntimeState`（`Idle / Working / WaitingApproval / WaitingExternal / Cooldown / Interrupted / Failed`）并引入心跳租约。
2. **P1（单机集群原语与可演进存储）**：
   - 将子代理硬限拒单改造为有界优先级排队队列与背压指标，并支持会话级角色权限/工具白名单预设；
   - 增加带 `delivery_id` 幂等的“静默注入 vs 唤醒投递”异步信箱、将 `pending_asks` 泛化为通用外部等待原语、在事件流增加 `decision / milestone / detail` 三级注意力分级标签；
   - 抽象 `StoragePort` 接口：单机默认保留零依赖 SQLite + JSONL，通过前置单写队列批量刷盘消除 `SQLITE_BUSY`，并将大对象剥离为独立 Blob、增加定期快照与闲置会话内存换出。
3. **P2（双极性控制面与拓展生态）**：
   - 完善生产级 HTTP/SSE 控制面与双向 ACP Server 入口，支持 Python/Node/Go 等任意语言宿主嵌入调用；
   - 打通 `pony-plugin-v1` 生产接线（`pony plugin` 管理与路径+哈希信任校验），并扩展支持 Bundle + Sidecar 常驻服务与桌面端沙箱 UI 槽位。
4. **P3（远期按需演进，当前仅预留端口）**：
   - 跨宿主机采用“单主控中心 + 反向连接边缘节点（`pony node`）”星型拓扑，复用现有单调 `seq` 实现断网补发；
   - 基于 `StoragePort` 按需扩展 PostgreSQL + 对象存储实现；
   - 轻量 WASM 规则沙箱通过 Cargo Feature 默认关闭，待有第三方不可信微插件诉求时再启用。

## Alternatives considered

1. **备选 A：仿照 DeepSeek Harness（Cordis）将 `pony-agent` 改造成“一切皆插件”的同进程热更新内核**。
   - **落选原因**：DeepSeek Harness 依托 TypeScript/Node.js 同进程动态模块加载与共享内存对象图；Rust 无稳定跨模块 ABI（ADR 0067 已明确否决 `dylib`），强行将主循环与核心存储拆为跨进程插件会导致极高的 IPC 维护成本，且容易破坏 `pony-agent` 强治理、不可绕过安全不变量的核心优势。采用“双极性纯净内核 + 分层拓展（Hook / 事件流 / Sidecar）”更契合 Rust 基因。
2. **备选 B：将 Router/Worker（类 Super-agent）或社媒运营编排直接写死进 `pony-agent` 内核**。
   - **落选原因**：会过早绑定单一多智能体拓扑与特定业务模型（工单/战役/渠道），阻碍未来在底座上生长出蜂群、辩论、流水线等其他多智能体架构。底座只提供会话隔离、双投递信箱、分级事件流与泛化挂起原语，编排拓扑交由上层框架决定。
3. **备选 C：用纯 Rust 从零自实现存储引擎替代 SQLite，或现在强制切换到 PostgreSQL**。
   - **落选原因**：从零自写具备崩溃恢复、跨三端刷盘安全与模式迁移的存储引擎风险极高且投入产出比极差；而在单机阶段强绑 PostgreSQL 会破坏 TUI/桌面端零依赖开箱即用体验。保留 SQLite + 单写队列并抽象 `StoragePort` 兼顾了当下轻便与未来可替换性。
4. **备选 D：当前直接引入完整 `wasmtime`（含 Cranelift JIT）与多主分布式一致性集群**。
   - **落选原因**：完整 JIT 会带来约 30MB+ 二进制体积与编译负担，且当前无第三方不可信微插件作者；跨宿主机分布式并非当前首要瓶颈，单机并发异步底盘未夯实前提前引入分布式只会放大调试复杂度。

## Acceptance criteria

1. **文档与账本闭环**：`docs/architecture/infra-evolution-blueprint.md`、本拟议 ADR 与对应 `backlog/log/<批次>.jsonl` 任务单落盘，且 `.meta/gates/adr-verify.sh` 与 `.meta/gates/backlog-gate.sh` 校验全绿。
2. **P0 落地验收**：单进程可并发运行 2+ 独立 `HostControlPlane` 实例；回合取消 1 秒内级联清理所有子任务与子进程；`get_agent_state(session_id)` 成为内部、UI 与外部查询唯一状态真源且支持重启中断识别。
3. **P1 落地验收**：单机 20 路并发会话高频写入零 `SQLITE_BUSY` 且无直接拒单；静默注入不触发模型调用；大附件剥离出 `session.jsonl` 且长会话可通过快照快速恢复。
4. **P2 落地验收**：外部异构语言客户端可通过 HTTP/SSE 驱动多会话并发与审批闭环；在不修改 `pony-agent` 内核代码的前提下，可通过 Bundle + Sidecar 挂载一套完整垂直业务（如社媒运营台）完成端到端压力验证。

## Risks

1. **与既有重构波次并行修改热点文件产生合并冲突**：`control_plane/mod.rs`、`subagent_runtime.rs`、`pony-storage` 均属热点模块，需严格遵循 `2026-11-29` 拆分波次顺序与 `AGENTS.md` 多会话 worktree 隔离纪律。
2. **过早泛化抽象导致工程节奏拖慢**：`StoragePort` 与泛化挂起原语应坚持“先服务好单机 SQLite + 真实审批/子任务两种场景”，避免为假想的远期需求编写过厚抽象层。
3. **跨层事件分级沦为形式**：若上层模型或工具未严格按 `decision / milestone / detail` 标注，仍会造成注意力过载，需在协议层对缺失或越级标注设置默认降级规则与契约测试。
