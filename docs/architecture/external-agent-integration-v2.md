# Pony 外部 AI Agent 接入演进方案（克制版：内核原语 + 编排解耦）

> 状态：架构设计提案（仅文档，未执行业务代码改动）
> 核对日期：2027-01-01
> 前置基线：`docs/architecture/acp-client-integration.md`（P0/P1/P2-CLI/B163/B174–B185 已交付）
> 工程定级：B 级（跨 crate 公共契约、外部进程生命周期与编排接缝演进）

---

## 1. 背景与核心设计原则

`pony-agent` 已通过 `crates/pony-acp`（L3 ACP 客户端层）落地了完整的 ACP v1 协议栈、stdio 双向传输、进程树回收、`ask_control` 审批桥接、`WorkspaceFsHandler` / `ManagedTerminalHandler`、`acp_delegate` 工具及 Tauri 薄入口。当前制约主流 AI Agent（Claude Code、Codex CLI、Gemini CLI、OpenCode、Cursor CLI、Antigravity、DeepSeek Harness 等）广泛接入的瓶颈，不在协议底层，而在**清单覆盖窄、结构化信号不足、未打通既有 Subagent / Agent Teams 编排接缝，以及桌面宿主审批不对称**。

结合对 `deepseek-ai/deepseek-harness`（Cordis 插件化 + Subagent Seam）与 `stablyai/orca`（多代理 ADE + ACP 注册表 + 原生桥接）的横向调研，本方案确立三条不可动摇的克制原则：

1. **机制下沉内核（Harness），策略上浮编排（Model / Skills / Workflows）**：内核只提供稳定、正交、可组合的通用原语（连接、会话句柄、结构化错误信号、物理隔离与治理闸门）；不把脆弱的配额自动热切、多账号凭据池、重型 DAG 调度器或每家 CLI 的动态方言脚本硬编码进 Rust 内核，为模型能力增长与上层 Skills（如 `dev-team`）/ Workflows 留足演进空间。
2. **协议优先、懒加载原生 Driver**：Phase 1 完全复用现有 ACP v1 单轨（含官方 `claude-acp` / `codex-acp` 适配器），仅在真实工作流中确认出现原生特性缺失或性能瓶颈时，再于 Phase 2 抽出极薄的 `ExternalAgentDriver` trait 按需补齐 Claude `stream-json` 或 Codex `app-server` 原生直连。
3. **消除双轨割裂**：外部 Agent 不再只是孤立的一次性 `acp_delegate` 工具，而是作为可选执行后端统一接入 `pony-agent` 现有的 `subagent` 与 `agent teams`（`spawn_teammate` / `send_message` / `interrupt_agent` / `use_worktree`）控制面。

### 边界划分（做什么 vs. 明确不做）

| 关注点 | Harness 内核职责（通用原语） | Non-Goals（留给 Model / Skills / Workflows） |
| :--- | :--- | :--- |
| **协议与清单** | 扩展 `BUILTIN_AGENTS` 声明式清单；支持静态 `env` 防挂起配置；按需抽薄 Driver trait | 不引入 Cordis 式动态插件树；不做 PTY 屏幕抓取、标题正则解析或外部 CLI Hook 注入 |
| **配额与冷却** | 如实暴露结构化错误码 `acp_rate_limited` / `acp_quota_exceeded`（含可选 `retryAfterMs` / `resetsAt`）并保留现场 worktree | 不在内核维护外部 CLI 多账号凭据池、不做 90% 阈值自动热切或自动摘要接力引擎 |
| **一次性 vs. 团队** | 暴露 `externalSessionId` / `resumeSessionId` 会话句柄；允许 `SubagentArgs` / `SpawnTeammateArgs` 选择外部后端 | 不另造独立“外籍队友”消息总线；单轮委派、多轮返工还是组队协作由模型/Skill 决策 |
| **安全与隔离** | 锁死 `useWorktree` 物理隔离、`ask_control` 审批、`ProcessTree` 进程树回收与 `CancellationToken` 硬取消 | 不在外部接入层另建重型 DAG 调度器或自动合并引擎；不做远程 SSH / Cloud VM Relay |
| **可用性体检** | 提供只读 `probe()`（二进制存在性 + 可选版本读取），向模型和 UI 如实反馈就绪状态 | 不自动代用户安装/升级第三方 CLI 或接管 OAuth 登录流 |

---

## 2. 现状核查与精确缺口（基于源码）

| 现状与缺口 | 源码位置 | 影响 |
| :--- | :--- | :--- |
| 内置清单仅含 `opencode` 与 `antigravity` 两条 | `crates/pony-acp/src/config.rs:116-129`（`BUILTIN_AGENTS`） | 主流原生 ACP 工具（Gemini / Cursor / DeepSeek Harness 等）需用户手写 JSON |
| 缺少本机二进制可用性探测 | `crates/pony-acp/src/config.rs`、`crates/pony-acp/src/host.rs:94-110` | 模型看到未安装的内置 Agent 盲调触发 `acp_spawn_failed`；前端无法展示就绪状态 |
| `acp_delegate` 仅支持单轮无状态调用，未透出底层已有能力 | `crates/pony-agent-core/src/agent/tools_orchestration.rs:268-323, 902-911` | `client.rs`/`session.rs` 已实现 `session/load` 与 `additionalDirectories`，但工具入参缺 `resumeSessionId`、`useWorktree`、`additionalDirectories` |
| 错误码未区分限流/配额耗尽 | `crates/pony-acp/src/transport.rs:167-189`（`AcpTransportError`） | 上层模型/Skill 无法将“配额冷却”与普通 `acp_agent_error` 区分开来做降级决策 |
| 桌面宿主桥未接线审批与能力 handler | `crates/pony-acp/src/host.rs:22-24, 161-199` | 桌面端 `acp_delegate_start` 遇 `session/request_permission` 一律 `cancelled`，与模型侧行为不对称 |
| 外部 Agent 与现有 `Subagent` / `Agent Teams` 编排割裂 | `crates/pony-agent-core/src/agent/orchestration.rs:23-65, 156-193, 2668-2745` | `SubagentArgs`、`SpawnTeammateArgs` 与 `execute_teammate_turn_with_engine` 已完整解耦 `mailbox`/`worktree_reuse`/`TeammateCancelGuard`，但尚不支持路由到外部 Agent |

---

## 3. 目标架构与原语设计

```text
模型 / Skills（dev-team 等） / Workflows / TUI & Desktop UI
                        │
        ┌───────────────┴───────────────┐
        ▼                               ▼
Subagent / acp_delegate        Agent Teams（spawn_teammate / send_message / interrupt_agent）
        │                               │
        └───────────────┬───────────────┘
                        ▼
        统一编排与治理控制面（crates/pony-agent-core）
        - mailbox / team_task / TeamRosterPanel / list_agents
        - worktree_reuse / write_scope / TeammateCancelGuard / ask_control
                        │
        ┌───────────────┴───────────────┐
        ▼                               ▼
  HostTurnEngine                ExternalAgentBackend（新增极薄接缝）
（Pony 自研 Rust 内核）         ├── Phase 1: AcpV1Driver（复用 crates/pony-acp）
                                └── Phase 2 (按需): ClaudeStreamDriver / CodexAppServerDriver
```

### 3.1 清单扩展、静态防挂起与轻量体检（`crates/pony-acp`）

1. **内置清单扩展（向后兼容 `~/.config/pony-agent/acp-agents.json`）**：
   - 在 `BUILTIN_AGENTS` 扩展主流原生 ACP 条目（均保持 `AcpAgentSpec` 现有字段兼容，新增字段一律 `#[serde(default)]`）：
     - `opencode`：`opencode acp`，默认静态 env 注入 `OPENCODE_ENABLE_QUESTION_TOOL=false`（规避 OpenCode 在 ACP 下因无法应答 `question` 工具而永久挂起的问题）；
     - `antigravity`：`agy acp`；
     - `gemini`：`gemini --acp`；
     - `cursor`：`cursor-agent acp`；
     - `deepseek-harness`：`dsh --profile acp`；
     - 可选兼容预设：`claude-acp`（`npx -y @agentclientprotocol/claude-agent-acp`）、`codex-acp`（`npx -y @agentclientprotocol/codex-acp`）。
   - `AcpAgentSpec` 预留可选 `protocol: Option<String>`（缺省 `"acp"`），为 Phase 2 原生 Driver 留出零破坏扩展位。
2. **只读可用性体检（`probe`）**：
   - 新增 `probe_agent(spec) -> AcpAgentProbeResult { id, available: bool, resolved_path: Option<String>, version: Option<String>, reason: Option<String> }`。
   - 仅做本机 `PATH` 解析与有界超时的 `--version` 探测（不发起网络请求、不触碰 OAuth 登录态）。
   - 接入 `pony acp --list` / `pony acp --doctor`、`acp_list_agents`（扩展 `AcpAgentSummary` 的 additive 可选字段），并在模型工具描述或清单查询中优先呈现 `available == true` 的 Agent。
3. **结构化限流/配额错误码细分**：
   - 在 `AcpTransportError`（`crates/pony-acp/src/transport.rs:167`）中以 additive 方式区分 `RateLimited { message, retry_after_ms }`（错误码 `acp_rate_limited`）与 `QuotaExceeded { message, retry_after_ms }`（错误码 `acp_quota_exceeded`），在工具结果 JSON 中透出 `retryAfterMs` 与当前 `worktreePath` / `externalSessionId`。
   - 内核不做自动切换；上层模型或 Skill 收到信号后，可直接携同一 `worktreePath` 换派其他 Agent 或切回 Pony 自有内核接力。

### 3.2 统一接入 Subagent 与 Agent Teams 编排接缝（`crates/pony-agent-core`）

核心思路：**复用现有 `orchestration.rs` 已经建好的全部团队基础设施，不新建第二套团队状态机**。

1. **Subagent / `acp_delegate` 原语补齐**：
   - 为 `acp_delegate`（`tools_orchestration.rs:902-911`）补充 3 个正交可选参数：`resumeSessionId`、`useWorktree`、`additionalDirectories`；返回 JSON 稳定包含 `externalSessionId` 与 `worktreePath`（若启用）。
   - 同步在 `SubagentArgs`（`orchestration.rs:23-65`）新增可选 `external_agent: Option<String>`（与 `provider_id`/`model_id` 互斥校验）：传入时走外部 Agent 执行路径，自动继承现有 `use_worktree`、`run_in_background`、`timeout_ms`、`cancellation` 与活跃注册表可见性。
2. **Agent Teams 兼容（外部 Agent 作为正式队友）**：
   - 在 `SpawnTeammateArgs`（`orchestration.rs:156-193`）新增可选 `external_agent: Option<String>`，在 `TeamRegistry` 中记录该队友的 `(external_agent_id, external_session_id)`。
   - **Host-Driven 回合模式（Phase 1，零侵入）**：
     - 当 Lead 调用 `spawn_teammate(name="codex-reviewer", external_agent="codex-acp", use_worktree=true, prompt=...)` 或后续 `send_message(to="codex-reviewer", ...)` 时，`drive_teammate_turn` 像驱动内部队友一样抽干 `mailbox` 生成 `combined_prompt`；
     - 若该队友绑定了 `external_agent`，则在 `execute_teammate_turn` 分发口路由到外部会话驱动：首次调用 `session/new`（在复用 worktree 内）并持久化返回的 `external_session_id`；后续轮次优先走 `session/load` / `session/resume` 续接上下文（若对端返回 `-32601` 不支持恢复，则回退新建会话并携带上一轮摘要，同时在状态中诚实标注）；
     - 本轮结束后，宿主自动将外部队友的 `finalText` 结算回 Lead 收件箱与团队状态；
     - `interrupt_agent` 直接触发既有的 `TeammateCancelGuard` → `CancellationToken` → `session/cancel` + `ProcessTree` 回收；`list_agents` 与前端 `TeamRosterPanel` 无缝展示外部队友。
   - **单轮中途主动通信的演进预留（不在 Phase 1 强做）**：外部 Agent 默认在独立进程运行，单轮中途无法直调 Pony 内部 `send_message` / `team_task_update`。未来若确有“外部队友在执行中途跨队友发消息”的强需求，只需利用 `crates/pony-acp/src/config.rs:73-77` 已实现的 `mcpServers` 透传机制，按需挂载一个轻量 `pony-team-mcp` stdio server，无需改动编排内核。

### 3.3 桌面宿主审批收口（`crates/pony-acp/src/host.rs`）

- 为 `host::run_delegation` 补充可选 `PermissionHandler` 注入入口（Tauri 命令层传入 `GovernedDispatcher` 构造的 `DispatcherPermissionHandler`），消除“模型委派能弹窗审批、桌面端直接启动一律 `cancelled`”的不对称；未提供 handler 时维持 fail-closed。
- 在 `DispatcherPermissionHandler` 之上支持单次委派作用域内的轻量“本次会话记住允许”（内存态、随会话关闭自动销毁，不持久化全局白名单），缓解 Antigravity 等缺少 `allow_always` 的确认摩擦，同时守住安全底线。

### 3.4 Phase 2：按需懒加载原生 Driver（暂不提前实现）

当且仅当 Phase 1 真实使用中暴露出 ACP 适配器的明确瓶颈（如 Claude Code 缺少 `--bare`/`--json-schema`/`earlier_results`、Codex 缺少 `codex app-server` 的 `thread/resume` 重连回放或 npx 桥接冷启动过慢）时，再启动 Phase 2：

1. 在 `crates/pony-acp`（或独立轻量 trait 模块）抽象极薄的 `ExternalAgentDriver` trait：`probe` / `connect` / `start_or_resume_session` / `prompt_stream` / `cancel` / `close`，以及与协议版本解耦的内部 `ExternalAgentEvent`（同时为未来 ACP v2 升级提供缓冲层）。
2. 按需落地两个原生 Driver：
   - **`ClaudeStreamDriver`**：直连 `claude -p --input-format stream-json --output-format stream-json --verbose --include-partial-messages`，显式校验 `result.is_error`（不轻信 `subtype == "success"`）并消费 `earlier_results`；支持 `--resume <session_id>`。
   - **`CodexAppServerDriver`**：直连 `codex app-server`（stdio JSON-RPC 2.0），支持 `thread/resume`；若走 CLI fallback 则强制将 `-s workspace-write` 置于 `resume` 子命令之前（规避 Codex #69701 静默退化为只读的已知缺陷）。

---

## 4. 分期实施与 Dev Team 门禁路线

本方案按 **B 级任务** 门禁分阶段推进（先建回归基线 → 契约冻结 → 独立 Test Agent 锁红 → DAG 并行 Executor → 至少 2 路独立对抗审查 + 真实 CLI 冒烟）：

| 阶段 | 核心交付 | 建议并行写域（`write_scopes`） | 验收门禁 |
| :--- | :--- | :--- | :--- |
| **Phase 1A（ACP 原语补齐）** | 扩展 `BUILTIN_AGENTS` + 静态防挂起 env + `probe()` + `acp_rate_limited`/`acp_quota_exceeded` 错误码 + `host.rs` 审批接线 | W1a: `crates/pony-acp/src/{config,probe,transport,host}.rs`<br>W1b: `crates/pony-cli/src/`（`--doctor` / 列表状态）<br>W1c: `src/types/acp.ts` + `src-tauri/src/commands/acp.rs` | 契约单测全绿 + `layering:check` + `contract:check` + 至少 2 个本机真实 ACP CLI 冒烟 |
| **Phase 1B（Subagent & Agent Teams 接缝）** | `acp_delegate` 增 `resumeSessionId`/`useWorktree`/`additionalDirectories`；`SubagentArgs` 与 `SpawnTeammateArgs` 增 `external_agent`；`execute_teammate_turn` 路由外部会话（Host-Driven 模式） | W2a: `crates/pony-agent-core/src/agent/orchestration.rs` + `orchestration_registry.rs`<br>W2b: `crates/pony-agent-core/src/agent/tools_orchestration.rs` + `schema.rs`<br>W2c: 独立验收测试（fake ACP agent 跑通 `spawn_teammate → send_message → interrupt_agent` 全链路） | 既有 `cargo:test:regression` 零退化 + 独立对抗审查（并发取消/worktree 复用/孤儿进程回收）+ 真机多轮对话冒烟 |
| **Phase 2（按需触发）** | `ExternalAgentDriver` trait + `ExternalAgentEvent` + `ClaudeStreamDriver` / `CodexAppServerDriver` | 按具体触发的 Driver 独立拆分 | Fake 进程破坏性测试（畸形 JSON、中途 SIGTERM、限流/429、审批拒绝）+ 真机冒烟 |

### 决策翻转触发条件（Revisit Triggers）
- 若 Anthropic / OpenAI 官方推出原生内置（非独立 npm 桥接）且特性无损的 ACP v2 支持，Phase 2 直接收敛为升级 `AcpV2Driver`，无需维护独立 `stream-json` / `app-server` Driver。
- 若实际使用中高频出现“外部队友必须在单轮中途直接向另一队友发消息或更新共享任务板”，则新增轻量 `pony-team-mcp` 桥接并通过现有 `mcpServers` 注入，仍不侵入编排内核。
