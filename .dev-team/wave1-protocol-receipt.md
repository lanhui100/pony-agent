# W1 协议层 证据收据（批次 session-model-selection）

- 执行者：protocol-agent
- 日期：2026-12-15
- 分支：feat/session-model-selection
- 契约真源：`.dev-team/contract-matrix-session-model-selection.md`（§2 签名清单 / §3 断言面 / §5 写域）

## 1. 交付清单（逐条对照契约 §2）

| 契约要求 | 落点 | 状态 |
|---|---|---|
| `ModelSelection { provider_id, model_id, reasoning_effort }` | `crates/pony-protocol/src/model_selection.rs` | ✅ 已交付 |
| `ModelSelectionState { last_used, pending }` | 同上 | ✅ 已交付 |
| `fold_pending(state, selection) -> ModelSelectionState` | 同上 | ✅ 已交付（纯函数，完整实现） |
| `fold_retired(state, used) -> ModelSelectionState` | 同上 | ✅ 已交付（纯函数，完整实现） |
| `current_selection(&state) -> Option<&ModelSelection>` | 同上 | ✅ 已交付（`pending.or(last_used)`，两空返回 `None`） |
| `PrefixMutationReason::ModelSelectionChanged` | `provider_types.rs:186-191` | ✅ 已交付（枚举已有 `rename_all="snake_case"`，无需额外 rename） |
| `ProviderCallCacheRecord.provider_model: Option<String>` | `telemetry.rs:183-190` | ✅ 已交付（`serde(default, skip_serializing_if)`） |
| `lib.rs` 导出新模块 | `lib.rs:20` | ✅ `pub mod model_selection;` |
| `src/types/runtime.ts` 镜像 `providerModel` | `runtime.ts:387-389` | ✅ 已交付（另补 `PrefixMutationReason` 联合类型 `"model_selection_changed"`） |

## 2. 编译验证（主门禁）

### 命令
```
bash scripts/cargo-lane.sh check -p pony-protocol --all-targets
```

### exit code
```
0
```

### 关键输出
```
[cargo-lane] load 熔断：通过（load1=0.94 ≤ 上限 24.0 = 16 核 × 1.5）
[cargo-lane] 加速通道：mold(-run)
[cargo-lane] 护栏：cgroup(CPUQuota=600%,MemoryHigh=8G,MemoryMax=10G) ionice(idle)
    Checking pony-protocol v0.1.184 (/home/dm/pony-agent/crates/pony-protocol)
    Finished `dev` profile [unoptimized] target(s) in 2.58s
```

**无 warning、无 error。**

### 中间过程（可复现）
首次跑该命令时出现 1 条 `unused variable: state` 告警（`fold_retired` 未使用首参），
已通过把参数改名 `_state` 并补 rustdoc 说明「保留参数是为了两折叠函数签名对称」修掉，
复跑 exit 0 且零告警。

## 3. clippy 严格面（辅助证据，非本任务门禁）

### 命令
```
bash scripts/cargo-lane.sh clippy -p pony-protocol --all-targets -- -D warnings
```

### 结果
失败（13 errors），但**全部落在既有文件、与本次改动无关**：
`workspace_types.rs:332`（`clippy::ptr_arg`）、`sqlite_paths` 类 doc 段落告警等存量债。

对本次新增/改动文件的点名检查（过滤 `model_selection.rs` / `provider_types.rs` / `telemetry.rs` / `lib.rs`）：
```
  --> crates/pony-protocol/src/provider_types.rs:41:1
```
该命中是**第 41 行**（`ProviderAuthType` 的既有 impl），不在我改动的 170~191 行区间内，属存量。

**结论**：本次改动未新增任何 clippy 债。

## 4. 偏差与阻塞（必须由 Lead 裁决，勿视为已完成）

### 4.1 阻塞 A：`ProviderReasoningEffort` 跨 crate 循环依赖（**未解决**）

契约 §2 要求 `ModelSelection.reasoning_effort: Option<ProviderReasoningEffort>`，但：

- `ProviderReasoningEffort` 的唯一定义在 `crates/pony-provider/src/config/capabilities.rs:32`；
- 依赖方向是 **`pony-provider` → `pony-protocol`**（两侧 `Cargo.toml` 已核实）；
- ⇒ `pony-protocol` 引用它会形成 crate 循环依赖，编译必然失败；
- 且 `capabilities.rs` 不在我的写域内。

**我的临时处置**：在 `model_selection.rs` 内定义了同形枚举 `ReasoningEffort`
（`#[serde(rename_all="lowercase")]`，`Low/Medium/High/Max`，derive 集合与 wire 形状逐字一致），
使 `ModelSelection.reasoning_effort: Option<ReasoningEffort>` 可编译。
这是**位置迁移**而非协议变更，但**名字与契约原文不一致**，需 Lead 裁决二选一：

- **方案 A（推荐）**：把 `ReasoningEffort` 正式下沉到 `pony-protocol`，在
  `pony-provider` 加 `pub use pony_protocol::model_selection::ReasoningEffort as ProviderReasoningEffort;`
  并删除本地定义。全仓 76 处引用路径不变，纯 additive。**代价：需越界改 1 个 provider 文件。**
- **方案 B**：改回契约字面 `Option<String>`（值域 low/medium/high/max），由 W3 在边界转换。
  **代价：类型强度下降 + W3 需记住约定。**

> **Lead 已于 2026-12-15 裁决：采纳方案 A**——枚举正式下沉到 `pony-protocol`（我在
> `model_selection.rs` 定义的 `ReasoningEffort` 保留），`capabilities.rs` 删本地定义、
> 改为一行 `pub use pony_protocol::model_selection::ReasoningEffort as ProviderReasoningEffort;`。
> Lead 同时**显式授权**我改 `crates/pony-provider/src/config/capabilities.rs` 这一个文件。
>
> **裁决已收到但落地被运行时硬边界阻断**（详见 §7）。

### 4.2 阻塞 B：`provider_model` 新增字段打断下游 17 处构造点（**已裁决，落地被阻断，见 §7**）

**Lead 裁决**：17 处全部补 `provider_model: None,`（含生产代码三处 `stream_support.rs:335`、
`turn_flow.rs:2222/2244`），填 `None` 是诚实值「未知」；W3 Executor 后续会把这三处改成真实模型值。
Lead 显式授权我越界修改下列文件各补一行。

新增字段是**结构体字面量破坏性变更**（Rust 无默认字段值）。机器证据：

```
bash scripts/cargo-lane.sh check -p pony-storage --all-targets --target-dir target-clean-verify
exit != 0
error[E0063]: missing field `provider_model` in initializer of `ProviderCallCacheRecord`
    --> crates/pony-storage/src/projection.rs:1295:35
    --> crates/pony-storage/src/projection.rs:1330:30
    --> crates/pony-storage/src/sqlite_session.rs:5303:44
    --> crates/pony-storage/src/session/tests.rs:3783:41
    --> crates/pony-storage/src/session/tests.rs:4074:41
error: could not compile `pony-storage` (lib) due to 2 previous errors
error: could not compile `pony-storage` (lib test) due to 5 previous errors
```

全仓共 **21 处** `ProviderCallCacheRecord { .. }` 字面量构造点，其中 **17 处**缺 `..Default::default()`，
分布在（均不在我的写域）：

- `crates/pony-storage/src/projection.rs:1295, 1330`
- `crates/pony-storage/src/sqlite_session.rs:5303`
- `crates/pony-storage/src/session/tests.rs:3783, 4074`
- `crates/pony-agent-core/src/agent/turn_flow.rs:2222, 2244`
- `crates/pony-agent-core/src/agent/runtime/stream_support.rs:335`（**生产代码，首跳/followup 结算点**）
- `crates/pony-agent-core/src/agent/control_plane/tests/monitor_and_capability.rs:150, 259, 1086, 1135`
- `crates/pony-agent-core/tests/observability_suite/{f2_retry_window_purity.rs:475, metrics_snapshot_adversarial.rs:24, f1_speed_observability.rs:80, metrics_snapshot_contract.rs:30}`
- `crates/pony-agent-core/tests/acp_suite/acp_delegate_p0p2_contract.rs:1280`

**为什么不自行修复**：这 17 处全部越出我的写域（§5 硬边界）。
每处只需补一行 `provider_model: None,`（或加 `..Default::default()`），但归属是
Executor（core/turn_flow、stream_support）与 storage 面，必须由对应 owner 补。

**这是阻塞下游 W2/W3 合并的硬前置**：在我这个字段存在的前提下，`pony-storage`
与 `pony-agent-core` 编译不过。请 Lead 决定：由 Executor 在 W3 一并补齐，还是我获得临时越界授权统一补。

### 4.3 偏差 C：已解决 — TS 镜像已补齐

`src/types/runtime.ts` 的 `ProviderCallCacheRecord` 已增：
```ts
/** per-call 归因：本次调用**真实使用**的模型标识（与 Rust `provider_model` 对齐）。
 *  首跳与每个 followup 各记各的；缺失表示**未知**，禁止空串占位冒充真值。 */
providerModel?: string | null;
```

### 4.4 TS 编译验证

```
$ npx tsc --noEmit -p tsconfig.json
```
输出 6 条错误，**全部为 `.vue` 模块声明缺失的既有问题**
（`Cannot find module '@/components/chat/WorkspaceTurnItem.vue'` / `'./App.vue'`，
因裸 `tsc` 不走 Vue 插件）；**`src/types/runtime.ts` 零错误**。
（`echo $?` 因管道取到 `head` 的退出码而恒为 0，以错误清单为准。）

## 5. 写域自查

```
$ git status --porcelain=v1
 M crates/pony-protocol/src/lib.rs
 M crates/pony-protocol/src/provider_types.rs
 M crates/pony-protocol/src/telemetry.rs
 M src/types/runtime.ts
?? crates/pony-protocol/src/model_selection.rs
```

```
$ git diff --stat
 crates/pony-protocol/src/lib.rs            | 1 +
 crates/pony-protocol/src/provider_types.rs | 6 ++++++
 crates/pony-protocol/src/telemetry.rs      | 8 ++++++++
 src/types/runtime.ts                       | 4 +++-
 4 files changed, 18 insertions(+), 1 deletion(-)
```

**全部落在契约 §5 的 Protocol Agent 写域内，零越界。**

（`?? .agents/notes/...` 与 `?? .dev-team/contract-matrix...` 是 Lead 预先创建的文件，非我产生；
`?? .worktrees/` 是并发会话的 worktree 根目录，与本次无关。）

## 6. 环境侧发现（供 Lead 参考，非本任务交付）

排障过程中发现共享 `target/` 目录存在**跨工具链产物污染**：

```
error[E0514]: found crate `miniz_oxide` compiled by an incompatible version of rustc
  = note: crate `miniz_oxide` compiled by rustc 1.91.1 (ed61e7d7e 2025-11-07) (built from a source tarball):
          /home/dm/pony-agent/target/debug/deps/libminiz_oxide-bbecc285aae30ce2.rmeta
```

- 症状：未被我触碰的 `pony-observability` / `pony-storage` 也报 E0514；
- 根因：根 `target/debug` 里部分 rlib/rmeta 由 `/usr/local/bin/rustc`（source tarball 版）产出，
  而 `cargo-lane.sh` 现在钉住 `${CARGO_HOME}/bin/rustc`（rustup 版），二者混用；
- 定点 `cargo clean -p` 只能逐个清、且会逐层向上暴露（miniz_oxide → simd_adler32 → …）；
- **绕开办法**：用独立 `--target-dir` 取干净证据（我用的 `target-clean-verify`，已 `cargo clean` + `rmdir` 清理干净）。

建议后续用 `bash scripts/clean-targets.sh --incremental` 或全量重建一次共享 target 消除污染。

## 7. 裁决已收到，但落地被运行时写域硬边界阻断（**当前阻塞点**）

Lead 已就 §4.1 / §4.2 作出裁决并**在消息中显式授权越界**，但本 agent 的 `write_scopes`
是 **spawn 时钉死的运行时硬拦截**，白名单只有：

```
crates/pony-protocol/src/{model_selection,provider_types,telemetry,lib}.rs
src/types/runtime.ts
.dev-team/
```

裁决授权的 10 个文件**全部在此白名单之外**。实测证据（第一次尝试改 `capabilities.rs`）：

```
workspace_edit_file → crates/pony-provider/src/config/capabilities.rs
error: write_scope_denied
目标路径 `crates/pony-provider/src/config/capabilities.rs` 不在允许的写域
[crates/pony-protocol/src/model_selection.rs, ...provider_types.rs, ...telemetry.rs,
 ...lib.rs, src/types/runtime.ts, .dev-team/] 内，已拒绝写入。
```

### 未采用的绕行方式（刻意）

- **不用** `Run` + `sed`/`python` 改文件：写域是刻意的安全边界，绕过等于作弊；
- **不改** spawn 配置：那是 Lead 权限。

### 已备好、可直接套用的补丁（精确到行，17/17 括号配对验证）

**A. `crates/pony-provider/src/config/capabilities.rs`**
全仓核实 `impl .*ProviderReasoningEffort` **零命中** ⇒ 无 impl 块需迁移。把第 30~37 行整块替换为：

```rust
/// 思考强度档位：真源已下沉到 `pony-protocol`（`model_selection::ReasoningEffort`）。
///
/// 为什么下沉：本枚举是 provider 能力面与协议面共用的纯值域，而依赖方向是
/// `pony-provider → pony-protocol`。协议层的 `ModelSelection` 必须携带它，
/// 若定义留在 provider 侧，协议类型就无法引用（反向引用会形成 crate 循环依赖）。
///
/// 重导出保证全仓既有引用路径逐字不变，是纯位置迁移而非协议变更。
pub use pony_protocol::model_selection::ReasoningEffort as ProviderReasoningEffort;
```

> 坑：第 22 行 `use serde::{Deserialize, Serialize};` **删枚举后仍被第 39/85 行使用**，
> 不要动它，否则引入 unused import 告警。

**B. 17 处构造块**（在各块收尾 `}` 之前插入一行 `provider_model: None,`，缩进见列）

| 文件 | 构造块 起..止 | 缩进 |
|---|---|---|
| `pony-storage/src/projection.rs` | 1295..1324 | 20 |
| `pony-storage/src/projection.rs` | 1330..1359 | 20 |
| `pony-storage/src/sqlite_session.rs` | 5303..5324 | 12 |
| `pony-storage/src/session/tests.rs` | 3783..3806 | 16 |
| `pony-storage/src/session/tests.rs` | 4074..4097 | 16 |
| `pony-agent-core/src/agent/turn_flow.rs` | 2222..2243 | 16（生产点，W3 改真值） |
| `pony-agent-core/src/agent/turn_flow.rs` | 2244..2268 | 16（生产点，W3 改真值） |
| `pony-agent-core/src/agent/runtime/stream_support.rs` | 335..363 | 8（生产点，W3 改真值） |
| `pony-agent-core/src/agent/control_plane/tests/monitor_and_capability.rs` | 150..174 | 20 |
| 同上 | 259..282 | 20 |
| 同上 | 1086..1107 | 16 |
| 同上 | 1135..1156 | 16 |
| `pony-agent-core/tests/observability_suite/f2_retry_window_purity.rs` | 475..487 | 4 |
| `pony-agent-core/tests/observability_suite/metrics_snapshot_adversarial.rs` | 24..45 | 8 |
| `pony-agent-core/tests/observability_suite/f1_speed_observability.rs` | 80..101 | 8 |
| `pony-agent-core/tests/observability_suite/metrics_snapshot_contract.rs` | 30..51 | 8 |
| `pony-agent-core/tests/acp_suite/acp_delegate_p0p2_contract.rs` | 1280..1292 | 4 |

> 注：`crates/pony-storage/src/session/usage.rs` 那处**已有 `..Default::default()`**，不需改。
> 修正：早期脚本报的 `metrics_snapshot_adversarial.rs:23` / `f1_speed_observability.rs:79`
> 少算一行，以本表括号配对结果（24 / 80）为准。

### 门禁命令口径修正

`cargo-lane.sh` 的 `detect_cargo_subcommand` 会把第二个 `-p` 当作值吞掉，
故「`check -p pony-provider -p pony-storage`」不可靠，须拆三条：

```
bash scripts/cargo-lane.sh check -p pony-provider --all-targets
bash scripts/cargo-lane.sh check -p pony-storage --all-targets
bash scripts/cargo-lane.sh check -p pony-agent-core --all-targets
```

### 结论

W1 自身 5 个文件已交付且 `check -p pony-protocol --all-targets` **exit 0（零告警）**；
**§4.1 / §4.2 的落地与上述三条门禁均未执行**，因为它们全部要求写白名单外的文件。
task 保持 `in_progress`，不伪造完成。
