# W-A 写入点接线 · 执行回执（Executor-A）

> 契约真源：`.dev-team/contract-matrix-model-selection-l2-l3.md` §1.2 / §1.3 / §1.4
> 分支：`feat/model-selection-l2-l3`（未切分支、未 commit、未 push）
> 日期：2026-12-15

## 0. 一句话状态

**代码已全部落地，但编译被一处写域外的硬阻塞卡住**：`pony-agent-core` 的
`ModelSelection` 是私有 `use`，`pony-tui` 与 `src-tauri` 都无法命名该类型。
需要 Lead 在 core 补一行 `pub use`（详见 §5）。除此之外三条验证中**前端类型检查已 exit 0**，
两个 Rust 检查仅剩该单一错误。

## 1. 逐条对照契约

### §1.2 签名清单

| 位置 | 契约要求 | 落点 | 状态 |
|---|---|---|---|
| `crates/pony-tui/src/tui/state.rs` | `select_current_model` 在 `save_view` 成功后追加 `set_pending`；registry 经 `TuiState` 持有（新增字段 + 构造注入） | 字段 `pub model_selection_registry: Option<Arc<SessionModelSelectionRegistry>>`（`Default` = `None`）；新增 `publish_session_model_selection` + `attach_model_selection_registry`；`select_current_model` 用 `persisted` 布尔门控，**落盘成功后才写** | ✅ 完成 |
| `crates/pony-tui/src/tui/runtime_bridge/turn_sink.rs` | `build_turn_input` 按 §1.3 判定 | 见 §2 | ✅ 完成 |
| `src-tauri/src/commands/model.rs` | NEW `set_session_model_selection` | 已新建；`State<'_, HostControlPlane>` → `model_selection_registry()` → `set_pending` | ✅ 完成 |
| `src-tauri/src/commands/mod.rs` | 模块声明 | `pub(crate) mod model;`（字母序插在 `jobs` 与 `plan` 之间） | ✅ 完成 |
| `src-tauri/src/lib.rs` | 注册命令 | `use` 列表加 `model`；`generate_handler![…]` 加 `model::set_session_model_selection`（紧跟 `settings::save_delegation_pool`） | ✅ 完成 |
| `src/stores/providers.ts` | `selectModel` 落盘后 fail-soft 调 IPC | 见 §4 | ✅ 完成 |
| `src/types/provider.ts` | 若需要补类型 | 新增 `SessionModelSelectionRequest` | ✅ 完成 |

### §1.3 `build_turn_input` 的判定（本波最关键）

实际写法（`turn_sink.rs:591` 起）：

```rust
let session_selection_diverged = state
    .model_selection_registry
    .as_ref()
    .and_then(|registry| registry.current(&state.session_id))
    .is_some_and(|current| {
        current.provider_id.trim() != provider_id.trim()
            || current.model_id.trim() != model_id.trim()
    });
let (provider_id, model_id) = if session_selection_diverged {
    (None, None)
} else {
    (Some(provider_id), Some(model_id))
};
```

三个刻意的决定：

1. **不是简单改 `None`**：registry 为空 / 该会话无记录 / 记录与界面一致 ⇒ 逐字保持既有
   `Some(...)` 行为（契约 A3 的回归锁）。
2. **provider 或 model 任一不同即交棒**：只比 model 会漏掉「同模型换 provider」（跨协议族
   需要重建 transcript，W-B §2.4）。
3. **两边 `trim()` 后比较**：注册表落的是 `normalize_identity` 归一化后的值；拿未裁白的
   界面值直接比，`"m-a "` 与 `"m-a"` 会被误判成偏离，触发无谓交棒。

### §1.4 断言面

| ID | 断言 | 实现依据 | 谁验证 |
|---|---|---|---|
| A1 | 落盘更新 **且** `registry.current(session_id).model_id` 等于新模型 | `select_current_model` 里 `persisted` 门控 + `publish_session_model_selection(&m.id)` | Test-A |
| A2 | 落盘成功但 registry 未接线（`None`）⇒ 不 panic、不阻断 | `publish_session_model_selection` 首行 `let Some(registry) = … else { return; }`；**不发 notice**（落盘已成功，界面已说「已切换」，再弹一条只会让用户以为操作错了） | Test-A |
| A3 | registry 为空 ⇒ 传显式值（逐字等价） | `session_selection_diverged = false` 走 `else` 分支 | Test-A |
| A4 | `current` 与界面不同 ⇒ 两者均 `None` | 同上 `if` 分支返回 `(None, None)` | Test-A |
| A5 | 合法入参写入；空 `session_id` 返回 `Err` 不写入 | 命令内三段 `trim().is_empty()` 早退，均在任何写入之前 | Test-A |
| A6 | IPC 失败不抛错、本地落盘仍完成 | `publishSessionModelSelection` 内 `try/catch`，catch 只 `console.warn`；调用点 `void publishSessionModelSelection(...)`（不 await、不冒泡） | Test-A |

## 2. `set_pending` 现在有哪些生产调用方

| # | file:line | 触发路径 |
|---|---|---|
| 1 | `crates/pony-tui/src/tui/state.rs:1888`（`publish_session_model_selection` 内） | TUI `/models` 面板回车 → `select_current_model` → 落盘成功 → `set_pending` |
| 2 | `src-tauri/src/commands/model.rs:56` | 桌面端 `providerStore.selectModel` → `invoke("set_session_model_selection")` → `set_pending` |

**注意（诚实声明）**：调用方 1 与 2 的**上游生产注入**还有两处未接：
- TUI：`TuiState.model_selection_registry` 的注入点（`bootstrap.rs` 的 `run_tui`）未落，
  因该文件不在我的写域。**不注入 ⇒ TUI 侧 `set_pending` 实际不会被调用**（字段恒 `None`）。
- 桌面：调用方 2 已完整可用（`HostControlPlane` 由 `lib.rs` `.manage(...)` 注入，无需额外接线）。

## 3. Tauri 命令如何取到 registry

```rust
pub(crate) fn set_session_model_selection(
    control_plane: State<'_, HostControlPlane>,   // 与 host.rs 现有命令同款取法
    session_id: String, provider_id: String, model_id: String,
    reasoning_effort: Option<String>,
) -> Result<(), String>
```

`HostControlPlane` 由 `lib.rs` 的 `.manage(HostControlPlaneBuilder::desktop()…build())` 注册为
Tauri managed state，`model_selection_registry()` 返回 `Arc<SessionModelSelectionRegistry>`
（clone 的共享句柄，不夺所有权）。**没有发明新获取方式**，与 `commands/host.rs` 的
`State<'_, HostControlPlane>` 逐字同口径。

`reasoning_effort` 非法字符串 ⇒ `None` 而不是报错：取值域由 provider 能力面演化，
新增档位不该让旧前端整条写入失败；且 `None` 语义是「未指定、交给 provider 默认」，不是「最低档」。

## 4. 桌面 store 的 session_id 来源（含一处取舍）

`selectModel(providerId, modelId, sessionId?)` —— 加了**可选**尾参，向后兼容，仍同步返回 `void`。

解析顺序：显式入参 → `getFrontendRecorderStats().activeSessionId` → 空则跳过 IPC。

**取舍与理由**：没有用 `useRuntimeStore().sessionId`，因为 `runtime/orchestration.ts` 已静态
依赖 `useProviderStore`，反向 import 会成环（`vite build` 报 `INEFFECTIVE_DYNAMIC_IMPORT`，
且 lib 层测试会连带拉进整个 runtime store）。flight recorder 是 lib 层里**唯一**已被各会话
切换点（submit / switchSession / enterFreshSession）统一重绑的当前会话事实，借它读不新造
第二份真相。副作用：首轮提交前 `activeSessionId` 为空 ⇒ 跳过 IPC——此时不需要会话级状态，
下一跳的显式 `provider_id/model_id` 本来就是新选择。

## 5. 硬阻塞（需 Lead 处理，我无权改）

`crates/pony-agent-core/src/agent/model_selection.rs:23` 目前是**私有** `use`：

```rust
use pony_protocol::model_selection::{
    current_selection, fold_pending, fold_retired, ModelSelection, ModelSelectionState,
};
```

`pony-tui` 与 `src-tauri` 都不直接依赖 `pony-protocol`，故无法命名 `ModelSelection`。
需要的最小改动（additive 重导出，不动任何逻辑）：

```rust
use pony_protocol::model_selection::{
    current_selection, fold_pending, fold_retired, ModelSelectionState,
};
// 宿主侧（TUI / src-tauri）需命名 ModelSelection 才能构造写入值，而它们只依赖
// pony-agent-core、不直接依赖 pony-protocol。故在此 additive 重导出。
pub use pony_protocol::model_selection::{ModelSelection, ReasoningEffort};
```

我已尝试写入该文件，被写域守卫硬拒（`write_scope_denied`），符合边界约定。

**另一处**：`crates/pony-tui/src/tui/runtime_bridge/bootstrap.rs` 的 `run_tui`（及 demo 分支）
需在拿到 `control_plane` 之后加一行：

```rust
state.attach_model_selection_registry(control_plane.model_selection_registry());
```

同样不在我的写域。setter 已就绪（`attach_model_selection_registry`，返回 `&mut Self` 可链式）。

**第三处**：`crates/pony-tui/tests/tui_suite/main.rs` 需加 `mod model_selection_write_path;`
（测试目录，不在我写域；wa-test 已确认它只能写自己的用例文件）。

## 6. 验证命令与 exit code

| 命令 | 实测 exit | 关键输出 |
|---|---|---|
| `bash scripts/cargo-lane.sh check -p pony-tui --all-targets` | **101**（失败） | 唯一错误：`error[E0603]: struct ModelSelection is private` @ `state.rs:1888` |
| `bash scripts/cargo-lane.sh check --manifest-path src-tauri/Cargo.toml --all-targets` | **101**（失败） | 唯一错误：`error[E0603]: struct ModelSelection is private` @ `commands/model.rs:54` |
| `npx vue-tsc --noEmit -p tsconfig.json` | **0**（通过） | 无输出 |

> 上表为 2026-12-15 复跑实测（命令重定向到日志后取 `$?`，不是管道 exit）。
> 两个 Rust 检查**均只剩同一个根因**（core 的 `ModelSelection` 私有 `use`），无其他错误。
> **不声称 Rust 侧通过。**

期间修掉的自造错误（记录以备复核，均已实测消失）：
1. `save_view` 返回 `Result<ProviderRegistryView, String>`，我初写成 `Ok(())` ⇒ `E0308`，改 `Ok(_)`（`state.rs:1847` 现为 `Ok(_) => true`）。
2. `publishSessionModelSelection` 初版用 `Omit<…> & {sessionId: string | null}`，
   `Omit` 把 `sessionId` 收窄成 `string` 后再交叉 ⇒ TS2322，改显式对象类型 `{sessionId: string | null; …}`。
   `vue-tsc` 现已 exit 0。

## 7. 有无偏离契约

| 项 | 结论 |
|---|---|
| 写域 | **零越界**：只改/新建了授权路径。core 与 `bootstrap.rs` 的尝试被守卫拒绝后改为上报 Lead，未绕过。 |
| core runtime（W-B 写域） | 未触碰 |
| 测试文件 | 未写任何测试文件 |
| subagent/teammate | 未派生 |
| git | 未 commit / 未 push / 未切分支 |
| 契约语义 | 无偏离。唯一**主动加强**：A2 的「仅日志」我实现为「静默跳过」——不发 notice，理由见 §1.4 表 A2 行。若 Lead 要求必须有可见痕迹，我改成 `set_status_notice` 即可。 |
| `selectModel` 签名 | 加了**可选**尾参（`sessionId?`），非破坏性；wa-test 已同步该签名。 |
