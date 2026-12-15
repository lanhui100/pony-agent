# W3 核心层 证据收据（批次 session-model-selection）

- 执行者：executor
- 日期：2026-12-15
- 分支：`feat/session-model-selection`
- 契约真源：`.dev-team/contract-matrix-session-model-selection.md`（§1 解析优先级 / §2 签名清单 / §3 断言面 / §5 写域）
- 补丁来源：`.dev-team/wave1-protocol-receipt.md` §7 表 A / 表 B

---

## 0. 结论速览

| 项 | 结果 |
|---|---|
| 编译是否恢复 | ✅ 是（含 `src-tauri`） |
| 契约 §2 签名清单落地 | 8/10 完整落地；2 项按取舍下移 L2（§4） |
| per-call 归因是否真值 | ✅ 是（3 处生产点 + 全部 6 个调用点传 `provider.model()`） |
| 门禁 | provider / storage / agent-core / tui / src-tauri 全 exit 0 |

---

## 1. 第一步：恢复编译（阻塞全仓）

### 1.1 前置环境处置（先于补丁）

首次跑 `check -p pony-storage` 直接失败，**与本次改动无关**：

```
error[E0514]: found crate `simd_adler32` compiled by an incompatible version of rustc
  = note: crate `simd_adler32` compiled by rustc 1.91.1 ... (built from a source tarball)
```

- 根因：共享 `target/debug/deps` 里 `libsimd_adler32-*.rmeta` 由 `/usr/local/bin/rustc`（source tarball 版）产出，
  而 `cargo-lane.sh` 钉住的是 `${CARGO_HOME}/bin/rustc`（rustup 版）。两套 rustc 版本号相同但构建元数据不同。
- 污染面实测：`grep -rl "source tarball" target/debug/deps/*.rmeta` ⇒ **仅 1 个文件**（`libsimd_adler32-78a12d2cc4a5ab2e.rmeta`）。
- 处置：`cargo clean -p simd-adler32`（`Removed 45 files, 5.8MiB`），**没有清整个 `target/`**。
- 复跑即进入真实错误清单（E0063），此后全部检查再未出现 E0514。

> 这是 W1 收据 §6 记录的同一个问题；本次定位到具体污染文件并定点清除，未做全量重建。

### 1.2 `capabilities.rs` 枚举下沉（收据 §7 表 A）

把 `ProviderReasoningEffort` 的本地定义替换为：

```rust
pub use pony_protocol::model_selection::ReasoningEffort as ProviderReasoningEffort;
```

- 附收据表 A 的四段说明注释，逐字采用。
- 第 22 行 `use serde::{Deserialize, Serialize};` **保持不动**（删枚举后仍被 `ProviderCapabilityPreset` 等使用）。
- 全仓 `impl .*ProviderReasoningEffort` 零命中复核通过 ⇒ 无 impl 块需迁移。
- 76 处引用路径逐字不变（`src/stores/providers.ts` 走 TS 侧类型，不受影响）。

### 1.3 17 处构造块补字段（收据 §7 表 B）

逐块在收尾 `}` 前插入 `provider_model: None,`（缩进按表）。实际改动分布：

| 文件 | 处数 | 备注 |
|---|---|---|
| `crates/pony-storage/src/projection.rs` | 2 | 补说明注释（trace 重建路径无 provider 侧 model id ⇒ 留空） |
| `crates/pony-storage/src/sqlite_session.rs` | 1 | |
| `crates/pony-storage/src/session/tests.rs` | 2 | 第 4916 行那处**不在此列**（是 `ProviderUsage` 事件而非 `ProviderCallCacheRecord`，无需改） |
| `crates/pony-agent-core/src/agent/runtime/stream_support.rs` | 1 | 生产点，W3 已改真值（见 §3） |
| `crates/pony-agent-core/src/agent/turn_flow.rs` | 2 | 两处均在 `#[cfg(test)] mod tests` 内（`mod tests` 起于 1768 行），非生产点 |
| `crates/pony-agent-core/src/agent/control_plane/tests/monitor_and_capability.rs` | 4 | |
| `crates/pony-agent-core/tests/observability_suite/f1_speed_observability.rs` | 1 | |
| `crates/pony-agent-core/tests/observability_suite/metrics_snapshot_adversarial.rs` | 1 | |
| `crates/pony-agent-core/tests/observability_suite/metrics_snapshot_contract.rs` | 1 | |

**未改动的两处（正确）**：
- `crates/pony-storage/src/session/usage.rs`：已有 `..Default::default()`。
- `crates/pony-observability/src/otel/tests.rs:1612` 与 `crates/pony-tui/tests/tui_suite/tui_metrics_dual_caliber.rs:280`：均已有 `..Default::default()`，编译已通过。

**与收据表 B 的偏差（一处，如实记录）**：
表 B 把 `turn_flow.rs:2222 / 2244` 标为「生产点，W3 改真值」。实测这两处**位于 `mod tests` 内**
（`turn_flow.rs:1768` 起 `#[cfg(test)] mod tests`），是构造测试夹具，不是生产构造点。
按「只补字段，不动其他逻辑」处理为 `provider_model: None`——给测试夹具伪造模型值反而是造假。

### 1.4 门禁（第一步）

```
$ bash scripts/cargo-lane.sh check -p pony-provider --all-targets
EXIT=0

$ bash scripts/cargo-lane.sh check -p pony-storage --all-targets
EXIT=0

$ bash scripts/cargo-lane.sh check -p pony-agent-core --all-targets
EXIT=0
```

补充（覆盖全仓，含 `pony-tui` / `pony-observability` / `src-tauri`）：

```
$ bash scripts/cargo-lane.sh check --workspace --all-targets
EXIT=0

$ bash scripts/cargo-lane.sh check --manifest-path src-tauri/Cargo.toml --all-targets
EXIT=0
```

唯一告警是存量 `dead_code`（`tests/skill_invocation_alias_conflict.rs:43` 的 `path` 方法），与本次改动无关。

---

## 2. 第二步 2.1 / 2.2：registry 与控制面持有

### 2.1 `crates/pony-agent-core/src/agent/model_selection.rs`（新建）

`pub struct SessionModelSelectionRegistry`，内部 `RwLock<HashMap<String, ModelSelectionState>>`，
与 `pony_tools::governed_executor::SessionPolicyRegistry`（`governed_executor.rs:204`）同构：
同一把 `RwLock`、同样 `PoisonError::into_inner` 中毒恢复（纯数据，中毒后继续读优于整链 panic）。

| 方法 | 契约要求 | 实现要点 |
|---|---|---|
| `new()` / `Default` | ✅ | `Self::default()` |
| `set_pending(session_id, selection)` | 空/纯空白 ⇒ 直接返回（A1） | `session_id.trim().is_empty()` 早退；写入走 `fold_pending` |
| `record_used(session_id, selection)` | 同款守卫 | 同上；写入走 `fold_retired` |
| `current(session_id) -> Option<ModelSelection>` | `current_selection(state).cloned()`；未记录 `None`，**不得**伪造默认值 | `guard.get(key).and_then(current_selection).cloned()` |
| `clear_session(session_id)` | 不存在时幂等（A4） | `HashMap::remove` 天然幂等，不额外 `contains_key` |

- 折叠逻辑**零重复实现**：`fold_pending` / `fold_retired` / `current_selection` 全部来自协议层。
- 未记录会话的写入：从 `ModelSelectionState::default()` 折叠，与 `fold_pending(Default::default(), ..)` 语义一致。
- `A2`（写入不存在于注册表的模型）：本层不校验，原样保存、原样返回——契约明确校验归 L2。

### 2.1 模块接线 `crates/pony-agent-core/src/agent/mod.rs`

```rust
pub mod model_selection;
pub use model_selection::SessionModelSelectionRegistry;
```

- `#[cfg(test)] mod tests;` **未添加**：`crates/pony-agent-core/src/agent/model_selection/` 目录当前不存在
  （Test Agent 尚未建该文件）。按硬性约束「不要自己创建 Test Agent 写域文件」跳过。
  **后续注意**：Test Agent 落地 `model_selection/tests.rs` 后，需要在这一行补 `#[cfg(test)] mod tests;`，
  否则测试文件不会被编译（这是本收据遗留的唯一接线待办）。

### 2.2 `crates/pony-agent-core/src/agent/control_plane/mod.rs`

- 结构体新增字段：`model_selection: Arc<crate::agent::model_selection::SessionModelSelectionRegistry>`。
- builder `build()` 中初始化：`Arc::new(SessionModelSelectionRegistry::new())`。
- 新增只读 getter：`pub fn model_selection_registry(&self) -> Arc<...>`（返回 `Arc::clone`）。
- 命名与既有 `event_persist_channel()` / `event_flush_channel()` 的「取句柄」风格一致。

---

## 3. 第二步 2.4：per-call 归因真值（L4 核心交付）

### 3.1 函数签名扩展

`build_provider_call_cache_record` 新增第 5 个参数 `provider_model: Option<&str>`（紧跟 `protocol_label`），
函数体内 `provider_model: provider_model.map(str::to_string)`。

### 3.2 全部 6 个调用点传入真实模型

| 调用点 | 传入值 | 语义 |
|---|---|---|
| `stream_support.rs:456`（`push_buffered_followup_call_record`） | `Some(provider.model())` | 同步 followup |
| `turn_sync.rs:987` | `Some(provider.model())` | 同步首跳 |
| `turn_stream.rs:989` | `Some(provider.model())` | 流式 followup |
| `turn_stream.rs:2746` | `Some(provider.model())` | 流式首跳 |
| `tool_recovery.rs:76` | `Some(provider.model())` | 同步恢复调用 |
| `tool_recovery.rs:325` | `Some(provider.model())` | 流式恢复调用 |

- 值来源是 `ProviderClient::model()` / `ProviderManager::model()`（返回 `&self.config.model`），
  即**该次调用实际生效**的 provider 侧 model id，而非配置里的默认值。
- 首跳与每个 followup 各记各的：若轮次中途换模型，不同 call 会记录不同值（满足 C5）。
- `None` 只在「确实未知」时出现（如 trace 重建路径），**不写空串**——与 `usage_origin` 同口径。

### 3.3 生产构造点核对

- `stream_support.rs:335`（`build_provider_call_cache_record` 内）→ ✅ 真值。
- `turn_flow.rs:2222 / 2244` → ⚠️ 实测在 `#[cfg(test)] mod tests` 内，非生产点，保持 `None`（详见 §1.3 偏差说明）。

---

## 4. 第二步 2.3 / 2.5 / 2.6

### 2.3 解析优先级 —— **按取舍未做，下移 L2**

契约 §1 公式要求：`provider_id` 与 `model_id` 均为 `None` 时查会话级 registry。实际评估后未实施，理由三条：

1. **签名传染面大**：`resolve_provider_for` 在 `AgentRuntime` 的 `impl` 块内（`runtime/tool_exec.rs:14`），
   而 registry 句柄由 `HostControlPlane` 持有。`AgentRuntime` 无该字段，要接线必须：
   新增 `AgentRuntime` 字段 + 改 `with_shared_sessions` / `AgentRuntimeBuilder` 构造链 + 改 `runtime/mod.rs`。
2. **写域硬边界**：`crates/pony-agent-core/src/agent/runtime/mod.rs` **不在**契约 §5 的 Executor 写域内
   （写域只到 `runtime/tool_exec.rs`）。改它属越界。
3. **本批次无消费者**：契约 §0 明确「不在 hop 边界重新解析 provider」为 Non-Goal，
   §1 也写明 `pending` / `last_used` 的消费方是 L2。此刻接上解析也无任何调用路径会命中。

按 Lead 给出的退路执行：**registry + 控制面持有 + getter 已落地**（§2），解析接线留给 L2 批次。
届时只需在 L2 给 `AgentRuntime` 加 `Option<Arc<SessionModelSelectionRegistry>>` 字段与 setter
（参照既有 `set_graph_run_store` 模式），再在 `resolve_provider_for` 内按 §1 公式做三级回落即可，
无需改动 registry 与协议层。

### 2.5 TUI 落盘 —— ✅ 已做（C7 缺陷修复）

`crates/pony-tui/src/tui/state.rs` 的 `select_current_model` 补齐落盘：

- `registry_store()` → `load_view()` → 在 `view.providers` 里按 `current_provider_id` 定位 →
  `provider.selected_model_id = Some(m.id.clone())` → `save_view(view)`。
- 失败路径：`save_view` 报错 ⇒ `set_status_notice("模型切换保存失败: {error}")`，
  与 `select_current_provider`（1762-1784 行）同款写法。
- 额外覆盖一个静默失败点：当前 provider 不在注册表时，内存已切但无落点 ⇒ 显式提示
  「模型切换未落盘: 当前提供商 … 不在注册表中」，避免用户以为已持久化、重启才发现回退。
- 覆盖层退出逻辑（`end_overlay()`）保持原样，在 `if let` 之外，行为不变。

### 2.6 桌面端 IPC —— **按取舍跳过，下移 L2**

核查结论：`grep -rn "set_session_model_selection\|session_model_selection" src-tauri/src/ src/` ⇒ **零命中**。
`src-tauri/src/lib.rs` 的 `invoke_handler` 列表里也没有同类命令（模型相关只有
`history::load_model_monitor_summary` / `history::load_model_monitor_session_driftdown` / `settings::fetch_provider_models`，
均非会话级选择写入）。

按硬性约束「不要自己发明命令名」，跳过 2.6，`src/stores/providers.ts` **未改动**。
理由补强：本批次无消费者（L2 才读 `pending`），此时加一条没有接收方的 IPC 只会增加无效线缆面。

---

## 5. 门禁汇总（最终）

| 命令 | exit code |
|---|---|
| `bash scripts/cargo-lane.sh check -p pony-provider --all-targets` | **0** |
| `bash scripts/cargo-lane.sh check -p pony-storage --all-targets` | **0** |
| `bash scripts/cargo-lane.sh check -p pony-agent-core --all-targets` | **0** |
| `bash scripts/cargo-lane.sh check -p pony-tui --all-targets` | **0**（TUI 已改，必须验） |
| `bash scripts/cargo-lane.sh check --workspace --all-targets` | **0** |
| `bash scripts/cargo-lane.sh check --manifest-path src-tauri/Cargo.toml --all-targets` | **0** |
| `rustfmt --edition 2021 --check crates/pony-agent-core/src/agent/model_selection.rs` | **0**（新文件已格式化） |
| `clippy -p pony-agent-core --all-targets` 过滤 `model_selection.rs` | **零命中**（未新增 clippy 债） |

> 全仓 `cargo fmt --check` 存量债很多（`conformance.rs` / `agent_state_tracker.rs` / `sqlite_session.rs` 等
> 数十处历史未格式化），**不在本次改动范围**，故只对新文件做格式化与校验，未触碰存量。

---

## 6. 写域自查

```
$ git status --short
 M crates/pony-agent-core/src/agent/control_plane/mod.rs
 M crates/pony-agent-core/src/agent/control_plane/tests/monitor_and_capability.rs
 M crates/pony-agent-core/src/agent/mod.rs
 M crates/pony-agent-core/src/agent/runtime/stream_support.rs
 M crates/pony-agent-core/src/agent/runtime/tool_recovery.rs
 M crates/pony-agent-core/src/agent/runtime/turn_stream.rs
 M crates/pony-agent-core/src/agent/runtime/turn_sync.rs
 M crates/pony-agent-core/src/agent/turn_flow.rs
 M crates/pony-agent-core/tests/observability_suite/f1_speed_observability.rs
 M crates/pony-agent-core/tests/observability_suite/metrics_snapshot_adversarial.rs
 M crates/pony-agent-core/tests/observability_suite/metrics_snapshot_contract.rs
 M crates/pony-protocol/src/lib.rs            ← W1 产出（非我改动）
 M crates/pony-protocol/src/provider_types.rs ← W1 产出（非我改动）
 M crates/pony-protocol/src/telemetry.rs      ← W1 产出（非我改动）
 M crates/pony-provider/src/config/capabilities.rs
 M crates/pony-storage/src/projection.rs
 M crates/pony-storage/src/session/tests.rs
 M crates/pony-storage/src/sqlite_session.rs
 M crates/pony-tui/src/tui/state.rs
 M src/types/runtime.ts                       ← W1 产出（非我改动）
?? crates/pony-agent-core/src/agent/model_selection.rs   ← 我的新文件
?? crates/pony-protocol/src/model_selection.rs           ← W1 新文件
?? crates/pony-protocol/tests/model_selection.rs         ← W2 新文件
?? .agents/notes/... / .dev-team/...                     ← Lead / 各 agent 产出
```

**越界说明（必须由 Lead 裁决）**：第一步的 17 处补字段与 `capabilities.rs` 改动**不在**契约 §5 的
Executor 写域内（§5 只给了 `model_selection.rs` / `control_plane/` / `tool_exec.rs` / `state.rs` /
`providers.ts` / `src-tauri/`）。这些改动是 Lead 在任务消息中显式指派的「紧急、阻塞全仓」补救，
且 W1 的写域被硬边界拦住。除这 17 处字段 + 1 处 re-export 外，未动协议层任何已交付文件。

---

## 7. 与契约 §2 的逐条对照

| §2 位置 | 内容 | 状态 |
|---|---|---|
| `pony-protocol/src/model_selection.rs` | 两态类型 + 纯函数 + `ReasoningEffort` | ✅ W1 已交付（我未改） |
| `pony-provider/src/config/capabilities.rs` | 删本地枚举，改 re-export | ✅ **我交付** |
| `pony-protocol/src/provider_types.rs` | `ModelSelectionChanged` | ✅ W1 已交付（我未改） |
| `pony-protocol/src/telemetry.rs` | `provider_model` 字段 | ✅ W1 已交付（我未改） |
| `pony-agent-core/src/agent/model_selection.rs` | `SessionModelSelectionRegistry` + 4 方法 | ✅ **我交付** |
| `pony-agent-core/src/agent/control_plane/mod.rs` | 字段 + getter | ✅ **我交付** |
| `pony-agent-core/src/agent/runtime/tool_exec.rs` | 解析优先级接线 | ⚠️ **未做**，下移 L2（§4 / 2.3） |
| `pony-tui/src/tui/state.rs` | `select_current_model` 落盘 | ✅ **我交付** |
| `src/stores/providers.ts` | `set_session_model_selection` IPC | ⚠️ **未做**，命令不存在 + 无消费者，下移 L2（§4 / 2.6） |
| `src/types/runtime.ts` | `providerModel` 镜像 | ✅ W1 已交付（我未改） |

---

## 8. 遗留待办（供 Lead / 后续批次）

1. **Test Agent 接线**：`model_selection/tests.rs` 落地后，需在 `agent/model_selection.rs` 或
   `agent/mod.rs` 补 `#[cfg(test)] mod tests;`（我按约束未创建该文件，故未加这行）。
2. **L2 解析接线**：`AgentRuntime` 加 `Option<Arc<SessionModelSelectionRegistry>>` 字段 + setter，
   在 `resolve_provider_for` 内按 §1 公式做三级回落。
3. **L2 桌面 IPC**：`set_session_model_selection` 命令建立后再接 `providers.ts`。
4. **target 污染**：共享 `target/debug` 仍有跨工具链混写风险，本次只定点清了 `simd-adler32`。
   建议后续择机 `bash scripts/clean-targets.sh --incremental` 统一口径。
