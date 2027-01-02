# Pony Agent 跨节点多 Agent 授权调度与统一网络架构计划

- **文档状态**：经多视角对抗审核修订的架构与实施计划（未执行业务代码改动）
- **核对日期**：2027-01-02
- **文档路径**：`docs/architecture/remote-agent-mesh-and-dispatch-plan.md`（配套技术选型 ADR 落 `.agents/notes/`）
- **适用范围**：`crates/pony-protocol`、`crates/pony-agent-core`、`crates/pony-http`、`crates/pony-cli`、`crates/pony-tui`、`src/`、`src-tauri/`

## 一、背景、目标与核心设计原则

当前 `pony-agent` 已分别落地了 `pony serve`（HTTP/SSE 控制面）、`pony web`（双模认证 + WebSocket）、`crates/pony-http`（可挂载多租户 Axum 路由器）、`pony acp-server`（本机 stdio JSON-RPC 2.0）以及 `pony node`（星型节点反向轮询），但这些入口直接暴露了底层网络部署形态，给用户和上层调度 Agent 带来过高的心智负担。

本计划的目标是将跨机器、跨网络的多 Agent 调度收敛为一套极简心智模型：**用户与上层 Agent 只需关心「有哪些节点在线、节点上有哪些 Agent 与资源、谁被授权能干什么、如何派活与验收」，完全屏蔽 IP、端口、NAT 与中继细节**；底层由工程层保障连通效率、零信任安全、分布式容错与面向未来的层级扩展性。

### 核心设计原则

1. **机制下沉内核，策略上浮编排**：内核只提供正交、极简的基础原语（双层信封传输、本地权限收紧、递减层级计数、人机身份隔离与租约熔断），不把脆弱的多层编排规则硬编码进 Rust 内核，为未来更强的模型与编排层留足演进空间。
2. **网络平权与自适应传输，任务单中心闭环**：物理节点之间无固定主从；对任意一次具体任务，存在唯一的 **Task Leader**（带单调 `leader_term` 防脑裂）负责拆解、派单与最终验收。
3. **人机身份物理隔离，边缘零信任兜底**：人类控制窗口拥有唯一主权，任何内部或外部 Agent 均无法冒充人类批准超权；目标节点本机安全闸门做最终 Fail-Closed 裁决，且以节点本地持久化状态作为唯一事实源。
4. **单二进制零额外运维包**：沿用 `pony` 单二进制形态，通过子命令（如 `pony hub`、`pony join`）切换节点角色，不引入数据库集群或外部消息队列等重型中间件。

### 明确不做（Non-Goals）

- 不从零自研复杂的 NAT 穿透打洞协议（STUN/ICE/TURN）；直连能力优先复用内网直达或 Tailscale / WireGuard 等现成虚拟网，无法直连时统一由轻量 WebSocket 中继兜底。
- 不在外部网关层引入 MCP Server 入口协议（仅保留 **HTTP REST + SSE/WS** 与 **ACP Server** 两种标准外部入口）。
- 不在内核维护跨机器共享文件系统假象；跨节点大产物与日志采用 Claim-Check 引用传递，代码交接显式通过 Git 分支、补丁或结构化摘要完成。
- 不把多节点协作硬编码为固定深度树，避免未来模型能力提升时受限。

## 二、整体架构与核心概念模型

```mermaid
flowchart TB
    Human["人类控制窗口 (桌面端 / Web / TUI)<br/>HumanOwner 主权 · 发起任务 · 批超权"]
    External["外部 Agent (第三方 / 工作流 / IDE / ACP)<br/>持 External Agent Token 接入"]
    Gateway["外部协议接入层 (HTTP REST+SSE/WS · ACP)<br/>单点或集群统一入口 · 访客鉴权"]
    Leader["Task Leader (当次任务主控 Agent)<br/>按逻辑名派活 · 裁剪权限 · 最终验收"]
    Direct["直连通道 (双向探针验证)<br/>内网 / Tailscale 优先"]
    Hub["目录与中继 Hub (无状态可重启)<br/>节点发现 · 反向长连转发兜底"]
    Gate["本机安全闸门 (目标节点 · 唯一裁决点)<br/>验签 · 权限收紧 · 原子审批 CAS · 租约看门狗"]
    Target["目标节点 Agent<br/>Pony / 外部 ACP 执行"]

    Human -->|"下发任务 / 设定上限"| Leader
    External -->|"HTTP 或 ACP 调用"| Gateway
    Gateway -->|"按目标路由至集群入口或指定节点"| Leader
    Leader -->|"双向探针通过走直连"| Direct
    Leader -->|"不可达或熔断降级中继"| Hub
    Direct --> Gate
    Hub -->|"反向 WS 长连转发"| Gate
    Gate -->|"红线内放行"| Target
    Gate -.->|"超权挂起 · 绕过 Agent 直达人类弹窗"| Human
```

### 核心概念定义

| 概念 | 定位 | 核心职责与边界 |
| :--- | :--- | :--- |
| **HumanOwner（人类主人）** | 跨设备统一主权身份 | 对应桌面端、Web 端、TUI 等人类交互窗口；基于持久化 `owner_root`（Ed25519 根密钥）签发设备密钥对，唯一拥有设定节点权限天花板、签发/吊销授权、批准临时超权的权限 |
| **Node（节点）** | 一台在线的物理机或运行环境 | 维护自身身份密钥与本地 SQLite 事实源、自动探测本地环境并发布能力名片、守住本机安全闸门 |
| **Agent（执行体）** | 挂载在节点上的可调度能力 | 通过逻辑地址寻址（如 `dev-server/pony`），既可以是本机 Pony，也可以是该节点经 `pony-acp` 托管的外部 Agent |
| **Grant（授权契约）** | 节点间/人机间/外部访客的能力授权 | 由节点主人签发并持久化，声明允许的调用方、目标节点白名单、`scopes`、最高 `PermissionProfile`、`max_remaining_depth`、`grant_version` 与有效期，支持随时吊销 |
| **Task Leader（任务主控）** | 绑定在单次任务上的动态总管 | 谁发起任务谁担任当次 Leader（附带 `leader_term` 防双主脑裂）；负责读取团队花名册、拆解任务、在权限红线内向下裁剪子任务权限与配额、最终验收结果 |
| **Gateway Adapter（外部接入层）** | 面向外部生态的薄协议适配器 | 仅支持 **HTTP REST+SSE/WS** 与 **ACP Server** 两种协议，负责访客鉴权并翻译为内部统一信封 |

## 三、网络拓扑、容错与统一信封协议

### 1. 控制面弱中心，数据面去中心，节点本地为事实源

- **节点目录与中继中心（`pony hub`）**：极轻量的无状态单进程服务，可部署在一台普通公网服务器（或内网公共区）。负责在线节点目录、公钥证书分发与 WebSocket 反向中继；对每个 `node_id` 施加连接数、速率与中继字节配额限流，防单节点异常雪崩打挂全集群。
- **节点本地为事实源（Source of Truth）**：Hub 允许随时无状态重启；每个节点本地使用轻量 SQLite/WAL 持久化 `delivery_id` 幂等表、在途 `task.dispatch` / `PendingApproval` 状态机、持久化 `Grant` 与有界 `session.event` 环形日志。Hub 重启后节点携带当前在途任务与未决审批快照自动重注册。
- **自适应通路与防抖动机制**：
  - **双向探针校验**：仅当两个节点通过携带随机 `nonce` 的双向 Ping/Pong 往返验证后，才允许升级为 Direct（内网/Tailscale）直连，杜绝非对称连通性导致的“假直连黑洞”。
  - **熔断与迟滞防抖（Anti-Flapping）**：Direct 连续失败或 RTT 异常时熔断降级至 Hub 中继并进入冷却期（60s–300s）；WS 应用层配置短心跳（如 10s ping / 25s timeout）快速清理半开连接。
  - **流内有序与无损切换**：所有逻辑会话通道携带单调 `(stream_id, conn_epoch, seq)` 与 `ack_seq`。直连与中继切换时递增 `conn_epoch` 并执行 `resume_from_seq` 续传握手，接收端严格丢弃低代次帧并按 `seq` 重组去重，绝不依赖跨设备墙上时钟 `timestamp_ms` 做因果排序。

### 2. 双层信封协议（Phase 1 冻结 Wire Format）

所有跨节点通信统一走一套双层信封格式（定义于 `crates/pony-protocol` 纯值类型，不依赖运行时或工具 crate），Phase 1 即一次性冻结全部安全与加密字段，避免 Phase 4 破坏性重构：

- **外层路由头（Hub 可见，同时纳入签名与 AEAD AAD 防篡改）**：`version`、`from_node_id`、`to_node_id`、`msg_id`、`timestamp_ms`（仅用于粗粒度时钟窗 `±60s` 校验）、`stream_id`、`conn_epoch`、`seq`、`key_id`、`key_epoch`、`alg`（Phase 1 在 TLS/Tailscale 通道下为 `"tls-only"`，Phase 4 切换为 `"x25519-chacha20poly1305"`）、`nonce`。
- **内层载荷（业务与安全数据）**：`msg_type`、`root_task_id`、`sender_signature`、`payload`。

### 3. 统一消息类型与优先级分层

为避免高频流式文本或日志塞满队列导致控制指令饥饿（HoL Blocking），信封在 WS 传输与本地分发层按三档优先级隔离：

| 优先级 | `msg_type` | 承担职责 |
| :--- | :--- | :--- |
| **高优（控制面，不受 256 邮箱深度限制）** | `task.cancel`、`approval.request` / `approval.respond`、`lease.heartbeat` | 级联取消、超权审批与租约续期，绝对优先发送与消费 |
| **中优（任务与信箱）** | `task.dispatch`、`mailbox.deliver`、`node.capability` | 派单、跨节点 `SessionMailbox` 投递与能力名片更新 |
| **低优（流式事件）** | `session.event` | 流式 delta、工具进度与日志；背压时允许合并/丢弃可重建中间帧 |

### 4. 控制面与大载荷分离（Claim-Check 模式）

现有 `SessionMailbox` 单条消息上限 200KB、WS 帧上限 1MB。编译日志、大 `git diff` 或构建产物严禁直接塞进信封：信封内仅携带截断摘要（如首尾 4KB）与轻量 `artifact_ref`（`artifact_id`、`sha256`、`size_bytes`、`mime_type`、`ttl`、`origin_node_id`），大载荷按需走独立的分块流式通道（Direct HTTP Range 拉取，不可达时经 Hub 限流分块代理）获取。

### 5. 传输加密与 E2EE 演进

- **Phase 1 强制传输加密**：`node_cli.rs` 与新 `pony join` 升级支持并强制 `https://` / `wss://`，仅允许 `127.0.0.1` / `::1` 回环地址使用明文（内网/Tailscale 明文调试须显式传入 `--allow-insecure-local`）。
- **Phase 4 升级真 E2EE**：
  - 首次配对强制绑定带外信任根（含 `owner_pub_fingerprint`、`hub_pub_fingerprint` 与一次性配对 nonce 的口令/QR），每个节点由 `HumanOwner` 根私钥签发节点证书 `(node_id, ed25519_pub, x25519_pub, valid_until)`，彻底阻断 Hub MITM；
  - 会话加密采用临时协商/HKDF 派生每方向密钥 + 严格单调 64-bit 计数器作为 `ChaCha20-Poly1305` Nonce，并将规范化外层路由头作为 AEAD AAD；
  - 能力名片不再在 Hub 存储静态明文 `Team Key`，改为每节点 Ed25519 签名 + 按 `team_key_epoch` 封装 DEK，吊销任一节点时递增 `team_key_epoch`、轮换 DEK 并在签名黑名单中作废旧公钥。

## 四、人机身份隔离、权限体系与超权审批闭环

### 1. 人机身份物理隔离与多端信任锚

系统在代码层面硬性隔离 `HumanOwner`、`Agent` 与 `ExternalAgent` 三类主体（`PrincipalType`）：

- **统一 `HumanOwner` 信任锚**：首次初始化时生成 `owner_root`（Ed25519 根密钥，托管于本地/自托管 Hub SQLite 或 OS Keychain）。Windows 桌面端、Linux Web 端与 TUI 通过一次性短 TTL 配对流程各自注册独立设备密钥对与持久化 `device_id`，从而在无第三方中心 Auth Server 的前提下证明属于同一个人类主人。
- **防同机 OS 用户凭证窃取**：
  - Desktop 端高危签名强制触发 OS 级用户在场校验（Windows Hello / TouchID / 交互确认）；
  - Web 端严格执行 `Secure; HttpOnly; SameSite=Strict` Cookie + 状态变更 CSRF 校验 + WebSocket Upgrade `Origin` 白名单；
  - TUI 本地鉴权采用独立交互挑战或受限权限 IPC，严禁将人类静态 Token 暴露在 Agent 子进程环境变量中。
- **硬性角色边界**：任何 `Agent` 或 `ExternalAgent` 调用 `approval.respond`、修改本机权限天花板或管理 `Grant` 列表，一律由本机闸门直接返回 `403 Forbidden`。

### 2. 节点能力名片（自动探测 + 声明标签）

- **自动探测**：节点启动时自动采集 OS、CPU/内存、GPU、常用工具链（如 `cargo`/`node`/`docker`）以及本机 `pony-acp` 可用外部 Agent 列表。
- **人工声明**：通过配置文件或入网参数（`--label`、`--workspace`）补充业务语义（构建机角色、开放目录白名单、可访问内网服务）。
- 合并生成节点能力名片供团队花名册（Team Roster）注入给 Agent，使 Agent 理解物理节点边界（文件系统与硬件不共享），同时完全隐藏网络细节。

### 3. 三层权限单调收紧（Default-Deny 交集格）

最终生效权限由目标节点本机安全闸门在执行前强制取交集（复用 `crates/pony-protocol/src/execution_policy.rs` 的 `ExecutionPolicy::narrow()`，路径与命令经规范化防 `../` 与 symlink 逃逸，且默认拒绝）：

`最终生效权限 = 本机硬上限 ∩ 主人授出的 Grant ∩ 调用方本次下发的任务权限`

- **向下裁剪（免打扰）**：调用方可按任务收窄工具白名单、目录范围或压至 `ReadOnly`；高危 scope 设定短 TTL（如 15m–1h）防离线分区继续放行已吊销 Grant。
- **向上突破（强制拦截）**：超出本机上限或 Grant 红线的工具调用立即挂起。

### 4. 防篡改、防重放、防脑裂的跨设备审批闭环

1. **不可变意图绑定（防 TOCTOU & UI 欺骗）**：`PendingApproval` 签名覆盖域分离的规范化摘要（RFC 8785 JCS + SHA-256），完整绑定 `approval_id`、`root_task_id`、`to_node_id`、`target_agent_id`、`tool_name`、规范化 `args`、`policy_snapshot_hash`、`grant_version`、`nonce`、`expires_at` 与 `key_id`。UI 必须直接渲染规范化原始参数并转义控制字符；目标节点执行前重新计算即将调用工具的真实参数哈希，与签名一致才放行。
2. **源节点原子 CAS + 单次消费账本（防并发脑裂与重放）**：持有该 `PendingApproval` 的目标执行节点是唯一裁决点，使用本地 SQLite 原子 CAS 将 `(approval_id, nonce)` 从 `PENDING` 迁至终态并记录 `decided_by_device_id`（并发冲突遵循拒绝优先 `deny-wins`）。仅首次 CAS 成功触发执行，其余并发响应返回 `ALREADY_DECIDED`，随后向其他在线人类窗口广播 `approval.dismissed` 关闭弹窗。
3. **三类超时解耦**：严格分离 `transport_idle_timeout`（WS/SSE 心跳保活）、`execution_turn_timeout`（进入 `WAITING_APPROVAL` 时暂停计时）与有界的 `approval_ttl_ms`（如 5m–30m，到期 fail-closed 并广播取消）；审批到达时二次校验任务仍处于 `WAITING_APPROVAL` 且租约有效。

## 五、Agent Team 跨节点协作、动态层级与孤儿防护

### 1. 基于 `SessionMailbox` 的异步跨节点统一路由

- **分布式本地信箱**：每个节点的 `HostControlPlane` 各自维护本机 `SessionMailbox`（`crates/pony-agent-core/src/agent/mailbox.rs`），不设全网集中式总收件箱；需要跨重启可靠投递的派单信箱与去重表下沉至本地 SQLite。
- **消除同步/thread-local 陷阱**：现有 `orchestration.rs`（`spawn_teammate` / `send_message`）为同步接口且 `subagent_runtime.rs` 依赖 thread-local `ACTIVE_SUBAGENT_DEPTH`。跨节点改造必须先抽出显式传递的不可变上下文对象 `DispatchContext { root_task_id, remaining_depth, call_chain, policy, trace_id }` 替代 thread-local 真相源，并将 `MessageRouter` 设计为异步边界（旧同步调用点经 `spawn_blocking` + 有超时 channel 隔离，严禁持 `Mutex` 锁跨 `.await` 或跨网络 I/O）。
- **协作形态分层**：默认运行「Task Leader 单中心派单 + 子智能体专注交卷」模式；复杂并行任务由 Task Leader 在权限清单中显式放行特定队友间的点对点 `mailbox` 传话。

### 2. 动态层级参数 `remaining_depth` 与扇出/环路/孤儿防护

取代硬编码的 `SUBAGENT_RECURSION_DEPTH_LIMIT = 1`，采用主 Agent 动态传入的单一层级参数 **`remaining_depth`**，并配齐四条内核底线：

1. **父跳签名背书 + 服务端硬校验**：`remaining_depth` 写入父跳签名证明，目标节点强制 `child_depth <= min(parent_attested_depth - 1, grant.max_remaining_depth, local_global_fuse)`（初始全局熔断默认 `2`，以后改配置即可放开）。`remaining_depth == 0` 时既隐藏派单工具，也在服务端直接 `403` 拒绝派单 RPC。
2. **扇出与总量预算双控（防 Fan-out Bomb）**：除深度外，按 `root_task_id` 携带可拆分树级配额（`max_fanout_per_node`、`max_total_tasks`、`token_budget`、`wall_clock_deadline_ms`），父节点派发子任务时原子预扣额度，防止深度 2 扇出百倍打穿集群。
3. **语义级环路检测（允许合法跨端回跳）**：环路检测不简单按 `node_id` 禁重入（避免误杀 `mac → dev-server → mac` 做 UI 验收这类合法回跳），而是按 `(node_id, capability, task_scope)` 检测无进展环路，配合 `remaining_depth` 与总预算绝对兜底。
4. **租约死人开关（防分区孤儿失控）**：每次 `task.dispatch` 携带 `lease_ttl_ms`（如 30s–60s），远端执行节点在每个工具/turn 边界校验与上游的续租时间戳；一旦网络分区导致 `task.cancel` 无法送达且租约过期，远端节点本地强制触发 `CancellationToken` 终止进程树并落库 `ORPHAN_ABORTED`。

## 六、外部 Agent 接入层（单点与集群统一网关）

外部 Agent（Python/Node/Go 脚本、Dify/n8n 工作流、IDE、第三方编排器或 CI 机器人）无需理解内部双层信封与节点拓扑，统一通过外部协议接入层（Gateway Adapter）访问单点或整个集群。

### 1. 单点接入与集群接入同构

对外暴露完全一致的接口与鉴权模型，差异仅在**寻址目标**与 `target_mode`：

- **连接单点（`target_mode: pinned`）**：外部 Agent 直连某台具体节点入口，或在集群入口显式指定 `target: "dev-server/pony"`。目标节点离线时立即返回可重试 `503` 与 `retry_after`，不静默改派他处。
- **连接整个集群（`target_mode: leader`）**：外部 Agent 连接 `pony hub`（或开启网关的入口节点），不指定具体节点，直接交由集群入口的 Task Leader（带 `leader_term` 与 `idempotency_key` 亲和路由）按花名册自动拆解并调度多节点。

### 2. 两种标准外部协议适配（仅保留 HTTP 与 ACP）

| 外部协议 | 适用外部 Agent 类型 | 复用基础与改造要点 |
| :--- | :--- | :--- |
| **HTTP REST + SSE / WebSocket** | 通用后端服务、Python/Node/Go 自研 Agent、Dify/n8n 等工作流平台 | 统一单一 HTTP 栈（消除 `crates/pony-http` Axum 与 `http_server.rs` 原生 Hyper 分裂），暴露 `/v1/sessions`、`/v1/turns`、`/v1/mailbox`、`/v1/events`、`/v1/ws`；外网入口强制剥离外部传入的 `X-Pony-*` 伪造头 |
| **ACP Server** | IDE 与原生支持 ACP 协议的外部编排宿主 | 将现有 `crates/pony-cli/src/acp_server.rs`（当前仅本机 stdio JSON-RPC 2.0）拆为**纯 JSON-RPC 分发核 `dispatch_rpc(principal, session_ctx, req)` + 可插拔传输层**：保留 stdio 给本机 IDE，新增 WSS/HTTP+SSE 远程适配器复用统一网关鉴权、显式 `session_id` 多路复用与 `idempotency_key` |

### 3. 外部访客安全边界（External Grant 与 E2EE 信任边界）

- **独立可吊销凭据**：由 `HumanOwner` 在人类控制窗口为每个外部 Agent 签发持久化 **External Agent Token**，绑定独立 `Grant`（节点白名单、`scopes`、最高 `PermissionProfile`、`max_remaining_depth`、有效期），随时可一键吊销。
- **明确的 E2EE 信任边界**：由于外部 Agent 仅持有 Bearer Token 而不具备内部节点 X25519 密钥对，`ExternalAgent → 网关` 采用逐跳 TLS 1.3；网关验权后以**网关自身节点密钥**签名断言 `PrincipalType::ExternalAgent`（携带 `gateway_node_id`、`external_token_id`、`grant_id`），严禁伪造 `HumanOwner` 或其他节点身份；任务抵达目标节点后，本机安全闸门独立校验网关公钥与 `Grant` 范围并执行 `ExecutionPolicy::narrow()` 最终裁决，超权照常弹窗至人类控制窗口。

## 七、基于现有 Crates 的改造地图

| Crate / 目录 | 现状基线 | 计划新增 / 改造内容 |
| :--- | :--- | :--- |
| `crates/pony-protocol` | 纯值类型与纯函数，已有 `ExecutionPolicy::narrow()`、`PermissionProfile`、`EventAttentionTier`、`acp_protocol.rs` | 新增纯值双层信封 wire format（含流序号、代次与 E2EE 预留字段）、统一 `msg_type`、`NodeCapabilityCard`、`Grant`、`DispatchContext` 与 `artifact_ref` 契约；保持零运行时/工具依赖 |
| `crates/pony-agent-core` | 单机同步 `orchestration.rs`、内存 `mailbox.rs`、thread-local `ACTIVE_SUBAGENT_DEPTH` 与硬编码 `SUBAGENT_RECURSION_DEPTH_LIMIT = 1` | 引入 `DispatchContext` 替代 thread-local 深度/策略传递；抽出异步 `MessageRouter` trait 与持久化信箱/去重/审批账本接缝；升级动态 `remaining_depth` + 树级配额与租约看门狗 |
| `crates/pony-http` | Library-only `axum::Router`（仅 `/v1/turns`、`/v1/workflows/runs/*`、`Principal`） | 与 `http_server.rs` 完成**单一 HTTP 栈收敛**；补齐 `PrincipalType`（`HumanOwner`/`Agent`/`ExternalAgent`）、强制 `has_scope()`、剥离外部 `X-Pony-*` 伪造头与跨重启会话归属隔离 |
| `crates/pony-cli` | 原生 Hyper `http_server.rs`、纯内存 `web_auth.rs`、stdio `acp_server.rs`、仅 `http://` + 只读执行器的 `node_cli.rs`、`node_hub_http.rs` | 将 `web_auth.rs` 迁移至 SQLite 持久化；`node_cli.rs` 强制 `https://`/`wss://` 并收敛为统一 `NodeTransport`（双向探针直连 + 反向 WS 隧道 + 优先级队列）；新增 `pony hub` / `pony join` 与受 `ExecutionPolicy` 约束的 `ControlPlaneCommandExecutor`；拆分 `acp_server.rs` 为分发核 + stdio/远程 WSS 传输适配器 |
| `src/`、`src-tauri/`、`crates/pony-tui` | 桌面端、Web 端与 TUI 已有本地会话与审批交互 | 统一接入 `HumanOwner` 设备配对认证（Desktop OS 用户在场校验 / Web `HttpOnly`+CSRF / TUI 交互挑战）、在线节点/花名册与 External Token 管理，以及带原始参数展示与消重的跨节点审批卡片 |

## 八、分阶段实施路线与验收标准

### Phase 0：单栈收敛与核心底座前置决策（防返工闸门）

- **交付内容**：
  - 确定并执行单一 HTTP 栈方案（将 `http_server.rs` 与 `pony-http` 统一，消除 Axum/Hyper 双栈分裂）；
  - 在 `crates/pony-protocol` 一次性冻结双层信封 wire format（含 `conn_epoch`/`seq` 与 Phase 4 E2EE 字段预留）及 `DispatchContext` / `Grant` 纯值契约；
  - 将 `web_auth.rs` 从纯内存迁至 SQLite 持久化，补齐 `owner_root` 信任锚、持久化 `Grant` 与 `PrincipalType` 模型。
- **验收标准**：HTTP 服务仅保留单一路由与鉴权栈；服务重启后已签发的设备凭据、External Grant 与吊销状态完整保留；外网携带伪造 `X-Pony-*` 头被强制剥离并 `401` 拒绝。

### Phase 1：安全跨节点 MVP 与外部 HTTP 接入

- **交付内容**：
  - 实现轻量 `pony hub`（节点目录 + 带限流的 WS 反向转发）与 `pony join`（强制 `https://`/`wss://`、自动探测上报能力名片、双向 WS 长连 + 心跳保活）；
  - 目标节点落地本地 SQLite 事实源（`delivery_id` 幂等表、在途任务状态机、有界 `session.event` 环形日志）、`ExecutionPolicy::narrow()` 本机安全闸门、高优控制通道与 `lease_ttl_ms` 租约死人开关；
  - 暴露单点与集群统一的外部 HTTP REST+SSE/WS 接入入口（`pinned` / `leader` 双路由模式 + External Agent Token 鉴权）。
- **验收标准**：内网/NAT 后节点经公网 `pony hub` 加密入网；外部 Agent 持受限 Token 经 HTTP 入口按逻辑名派活并流式收结果；越权工具被本机拦截；Hub 重启或网络分区超时后，远端孤儿任务按租约自动终止且无重复执行。

### Phase 2：多端人机审批闭环、大载荷分流与远程 ACP 入口

- **交付内容**：
  - 桌面端（Windows/macOS/Linux）、Web 端、TUI 接入统一 `HumanOwner` 设备密钥与多端审批通道，落地 RFC 8785 规范化意图签名、源节点原子 CAS（`deny-wins`）与单次消费账本、三类超时解耦，以及 External Agent Token 管理界面；
  - 落地 Claim-Check 大载荷分块拉取通道（解耦 200KB 邮箱与 1MB WS 帧上限）；
  - 拆分 `acp_server.rs` 为分发核 + stdio/远程 WSS 适配器，接入统一外部网关鉴权与 `ExternalAgent` 隔离。
- **验收标准**：任意内部/外部 Agent 调用审批或提权接口均返回 `403`；并发审批在源节点原子裁决无脑裂，修改已签参数触发哈希校验失败；远程 ACP 客户端经 Token 认证成功调度节点；数 MB 构建日志/diff 经 `artifact_ref` 稳定传回不触发 WS 断连。

### Phase 3：跨节点 Agent Team、动态层级与直连提速

- **交付内容**：
  - 重构 `orchestration.rs` / `subagent_runtime.rs` 摆脱 thread-local 依赖，接入异步 `MessageRouter`，支持跨节点 `spawn_teammate` 与按需授权的点对点 `mailbox` 传话；
  - 将 `SUBAGENT_RECURSION_DEPTH_LIMIT` 升级为父跳签名的动态 `remaining_depth` + `root_task_id` 树级扇出/总量配额 + 语义级防环 + 跨节点级联取消；
  - 落地内网 / Tailscale 双向 `nonce` 探针直连优先、失败熔断退避与 `conn_epoch`/`seq` 无损切流。
- **验收标准**：`mac-local` 派发 `remaining_depth = 1` 任务至 `dev-server`，`dev-server` 本机拉起队友协作并回传，恶意重置深度或超扇出配额被服务端硬拒绝；Tailscale 环境下直连不绕 Hub，中途断直连无缝切回中继且事件无乱序丢失；一键取消终止全链路子任务。

### Phase 4：内层端到端加密（E2EE）与盲中继加固

- **交付内容**：
  - 首次配对启用带外信任根（`owner_pub_fingerprint` + 一次性配对码），节点证书由 `HumanOwner` 根私钥签发；
  - 内层载荷切换为 `X25519 + ChaCha20-Poly1305`（外层路由头入 AAD，单调 64-bit 计数器 Nonce），节点能力名片升级为按 `team_key_epoch` 封装的密文托管；
  - 落地节点/Token 吊销即时断连与 `team_key_epoch` 轮换机制。
- **验收标准**：Hub 侧抓包仅可见外层路由头，篡改外层头立即导致 AEAD/签名校验失败；吊销任一节点后其在途连接立即断开且旧 `team_key_epoch` 无法解密新能力名片。

### 仓库工程治理与门禁对接

按仓库 `CLAUDE.md` 与 `docs/AGENTS.md` 规范，进入代码实施阶段时每步同步满足：

- 每个 Phase 动手前在 `.agents/notes/` 补齐带 `## Alternatives considered` 的 ADR 决策记录，并在 `backlog/log/` 批次日志留痕；
- 新增对外接口、网络 IO 或后台连接前同步更新 `docs/observability.yaml`；
- 代码合入前通过 `npm run verify`（含版本同步、ADR 校验、账本门、前端单测、Rust 检查）及 `npm run cargo:check:release`（确保 `pony-tui` / `pony-cli` release 构建一致通过）。
