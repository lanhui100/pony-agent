# 会话级模型选择 + per-call 归因 契约矩阵（批次 session-model-selection）

> 状态：契约冻结。Owner：Protocol Agent。Lead 2026-12-15 裁决。
> 对标真源：`deepseek-harness` 的 `packages/core/agent/src/model-selection.ts`（`pending` / `lastUsed` 两态投影）
> 与 `docs/upgrade-guide/v0.2.1-alpha.4/session-model-selection/guide.md`（"applies at the next step"）。
> 本批次只做 L1（选择真相源上移）+ L4（可观测性）。L2（hop 边界重解析）/ L3（跨模型连续性）为 Non-Goal。

## 0. 非目标（Non-Goals，硬边界）

- **不**在 hop 边界重新解析 provider（`handle_stream_tool_turn` 的 `provider: &ProviderManager` 签名不变）。
- **不**实现 model-switch notice 消息、窗口收缩强制压缩、思考强度降级登记。
- **不**改动 `ProviderManager` 的任何既有字段/构造语义。

## 1. 解析优先级公式（单一真源）

```
effective_selection(session, turn_input) =
    显式 TurnInput.provider_id/model_id         （最高优先，逐字沿用既有行为）
  ?? registry.pending(session)                  （已选未用）
  ?? registry.last_used(session)                （已用）
  ?? provider registry 默认选中项               （既有兜底，零变更）
```

- 显式分支必须与今天**逐字等价**：既有 13 个 `ProviderSelectionResolver` 实现零改动。
- `pending` / `last_used` 是**进程内会话级**状态，不落盘（落盘仍是 `providers.json` 的 `selected_model_id`）。
  理由：L2 才是它的消费方；本批次先建立正确的读路径与写入点，避免二次迁移。

## 2. 签名清单（path:line）

| 位置 | 内容 |
|---|---|
| `crates/pony-protocol/src/model_selection.rs` | **NEW** `pub struct ModelSelection { provider_id: String, model_id: String, reasoning_effort: Option<ReasoningEffort> }`；`pub struct ModelSelectionState { last_used: Option<ModelSelection>, pending: Option<ModelSelection> }`；纯函数 `fold_pending(state, selection) -> ModelSelectionState`、`fold_retired(state, used) -> ModelSelectionState`、`current_selection(&state) -> Option<&ModelSelection>`；**`pub enum ReasoningEffort { Low, Medium, High, Max }`（值域下沉，见 §7）** |
| `crates/pony-provider/src/config/capabilities.rs` | 删本地 `ProviderReasoningEffort` 定义，改 `pub use pony_protocol::model_selection::ReasoningEffort as ProviderReasoningEffort;`（全仓 76 处引用路径逐字不变） |
| `crates/pony-protocol/src/provider_types.rs` | `PrefixMutationReason` 增变体 `ModelSelectionChanged`（serde snake_case ⇒ `model_selection_changed`） |
| `crates/pony-protocol/src/telemetry.rs` | `ProviderCallCacheRecord` 增字段 `#[serde(default, skip_serializing_if = "Option::is_none")] pub provider_model: Option<String>` |
| `crates/pony-agent-core/src/agent/model_selection.rs` | **NEW** `pub struct SessionModelSelectionRegistry`（`RwLock<HashMap<String, ModelSelectionState>>`）；方法 `set_pending` / `record_used` / `current` / `clear_session` |
| `crates/pony-agent-core/src/agent/control_plane/mod.rs` | `HostControlPlane` 增字段 `model_selection: Arc<SessionModelSelectionRegistry>` + 只读 getter `model_selection_registry()` |
| `crates/pony-agent-core/src/agent/runtime/tool_exec.rs` | `resolve_provider_for` 在 `provider_id`/`model_id` 均为 `None` 时，先查会话级选择再回落（见 §1 公式） |
| `crates/pony-tui/src/tui/state.rs` | `select_current_model` 补 `save_view` 落盘（修复现存缺陷：当前只改内存 `self.model`） |
| `src/stores/providers.ts` | `selectModel` 落盘后追加一次 `set_session_model_selection` IPC（fail-soft，失败不阻断选择）——**DEVIATION: 下移 L2**。本批次该 IPC 不存在（`grep -rn "set_session_model_selection" src-tauri/ src/` 零命中），`selectModel` 维持「只改用户级偏好 + `scheduleRegistryPersist()` 落盘」，不追加无消费者的 IPC 面。理由见 ADR「代价与约束」与 Non-Goals。 |
| `src/types/runtime.ts` | `ProviderCallCacheRecord` 增 `providerModel?: string \| null` 镜像 |

## 3. 断言面（Test Agent 只读本表写断言）

| ID | 断言 |
|---|---|
| C1 | **两态折叠**：`fold_pending(state, sel)` 后 `pending == Some(sel)`、`last_used` 不变；`fold_retired(state, used)` 后 `last_used == Some(used)` 且 `pending` 清空。同一 selection 连续 set 两次幂等。 |
| C2 | **current 解析**：`current_selection` 返回 `pending ?? last_used`；两态皆空返回 `None`（**不得**回落到任何默认值）。 |
| C3 | **优先级**：显式 `TurnInput.model_id = Some("m-x")` 时，即使会话级 `pending = Some("m-y")`，解析结果必须是 `m-x`（显式优先，逐字等价既有行为）。 |
| C4 | **会话隔离**：session A 的 `pending` 不得影响 session B 的解析；`clear_session(A)` 后 A 回落 `last_used` 或 `None`，B 不受影响。 |
| C5 | **per-call 归因**：`ProviderCallCacheRecord.provider_model` 在首跳与每个 followup 都记录**该次调用真实使用的**模型；换模型（若发生）后不同 call 记录不同模型。键缺席表示未知，禁止空串占位。 |
| C6 | **枚举 additive**：`PrefixMutationReason::ModelSelectionChanged` 序列化为 `"model_selection_changed"`；旧记录反序列化（不含该变体）不报错。 |
| C7 | **TUI 落盘**：`select_current_model` 后 `providers.json` 的 `selected_model_id` 必须等于新选中模型（现状缺陷回归锁）。 |
| C8 | **桌面 fail-soft**：`set_session_model_selection` IPC 失败时，`selectModel` 仍完成本地注册表写入与落盘，不抛错、不清空用户选择。——**DEVIATION: 下移 L2**（IPC 本批次不存在，无断言对象；W2 未写该用例，符合预期）。 |

## 4. 对抗注入面（L2-AT，Test Agent 必做）

| ID | 注入 |
|---|---|
| A1 | `set_pending` 传空 `provider_id` / 空 `model_id` / 纯空白 ⇒ 必须拒绝（不写入），不得产生半有效状态。 |
| A2 | `set_pending` 传不存在于注册表的模型 ⇒ 本批次**允许写入**（校验归 L2），但 `current` 必须原样返回、不得静默改写。 |
| A3 | 并发 100 线程对同一 session 交替 `set_pending` / `record_used` ⇒ 无 panic、无死锁，终态是某一次完整写入（非撕裂）。 |
| A4 | `clear_session` 传不存在的 session ⇒ 幂等无副作用、不 panic。 |

## 5. 写域（正交，禁止跨界）

| 角色 | 写域 |
|---|---|
| Protocol Agent | `crates/pony-protocol/src/model_selection.rs`、`crates/pony-protocol/src/provider_types.rs`、`crates/pony-protocol/src/telemetry.rs`、`crates/pony-protocol/src/lib.rs`、`src/types/runtime.ts`、`.dev-team/contract-matrix-session-model-selection.md` |
| Test Agent | `crates/pony-protocol/tests/model_selection.rs`、`crates/pony-agent-core/src/agent/model_selection/tests.rs`、`crates/pony-tui/tests/tui_suite/model_selection_persistence.rs` |
| Executor | `crates/pony-agent-core/src/agent/model_selection.rs`、`crates/pony-agent-core/src/agent/control_plane/`、`crates/pony-agent-core/src/agent/runtime/tool_exec.rs`、`crates/pony-tui/src/tui/state.rs`、`src/stores/providers.ts`、`src-tauri/src/` |

## 6. 构建预算（强制）

- 一切 cargo 调用必须走 `bash scripts/cargo-lane.sh <args>`（`max_jobs_per_lane = 8`，跨 target 目录全局 flock，nice 5）。
- `--release` / 全量回归只由 Lead 走 `bash scripts/cargo-lane.sh --heavy` 独跑，与 lane 编译互斥。
- 日常小改先 `npm run check:fast`，收口用 `npm run cargo:check:shared`。

## 7. Lead 裁决记录（2026-12-15，W1 阻塞处置）

### 裁决 1：`ReasoningEffort` 值域下沉到 `pony-protocol`

Protocol Agent 报告：`ProviderReasoningEffort` 定义在 `crates/pony-provider/src/config/capabilities.rs:32`，
而 `pony-provider/Cargo.toml:10` 依赖 `pony-protocol` ⇒ protocol 反向引用会形成 crate 循环依赖。

裁决：**下沉**。`ReasoningEffort` 正式住在 `pony-protocol/src/model_selection.rs`；
`pony-provider` 侧改为 `pub use pony_protocol::model_selection::ReasoningEffort as ProviderReasoningEffort;`。
全仓 76 处引用路径（core 5 / provider 8 / tui 3 文件）逐字不变，是纯位置迁移而非协议变更。

理由：值域枚举本就该住在更底层；协议层需要它来表达 `ModelSelection` 的完整身份。
若 `capabilities.rs` 里有 `impl ProviderReasoningEffort` 块，一并迁到 protocol 侧（Rust 禁止为外部类型写 inherent impl）。

### 裁决 2：`provider_model` 字段的 17 处构造点本波补齐

Protocol Agent 报告：新增字段是结构体字面量破坏性变更（Rust 无默认字段值），
全仓 21 处构造点中 17 处缺 `..Default::default()`，其中 3 处是生产代码。

裁决：**本波全部补 `provider_model: None,`**，含生产点。

- 本波目标是让 workspace 恢复可编译，不能让 W2 红相卡在编译错误上；
- `None` 是诚实值（"未知"），不是伪装真值；
- **W3 Executor 负责把 3 处生产构造点改成真实模型值**（`stream_support.rs:335`、
  `turn_flow.rs:2222`、`turn_flow.rs:2244`），那是 L4 的核心交付，由 W3 测试锁住。
