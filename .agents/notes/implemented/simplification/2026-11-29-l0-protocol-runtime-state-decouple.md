# Agent Note: L0 协议层剥离运行态与全局可变状态（子批 1）

Status: implemented

## Problem

[2026-11-25-build-test-layering-and-workspace-crate-split.md](../../architecture/2026-11-25-build-test-layering-and-workspace-crate-split.md)
把仓库拆成 6 层 10 crate 后，名义上是纯契约/纯类型底座的 L0 `pony-protocol` 仍持有运行时与进程级
可变状态，使「L0 无运行态」这条分层承诺名存实亡：

1. `crates/pony-protocol/src/runtime_helper.rs` 内含两处 `OnceLock<tokio::runtime::Runtime>`，
   迫使 L0 在 `Cargo.toml` 里声明 `tokio(rt, rt-multi-thread)`——一个纯契约 crate 因此拉起了
   多线程运行时特性，任何依赖协议的下游都被动继承这份运行态。
2. `crates/pony-protocol/src/todo.rs` 持有进程级 `TODO_STORE: Mutex<Option<HashMap<..>>>`，
   且读写函数与契约类型混在同一文件，读代码时无法区分「这是线上格式」还是「这是进程内缓存」。
3. `crates/pony-protocol/src/cost.rs` 持有 `BUDGET_USD_BITS: AtomicU64`（宿主注入的预算缓存），
   让纯计价模块也有了可变状态。

三者共同后果：L0 无法被当成「无状态、可任意并行使用」的底座；隔离性只能靠 nextest 的
进程级隔离兜住，单进程内并行测试必然互染。

## Decision

按归属把「契约」与「状态」拆到各自的家，**契约类型的家不变，状态的家下移**：

| 内容 | 迁移前 | 迁移后 | 依据 |
|---|---|---|---|
| 共享运行时（`block_on` / `TestRuntimeGuard`） | `pony-protocol::runtime_helper` | `pony-provider::runtime_helper` | 运行时设施属于 provider 层；`pony-tools`/`pony-agent-core` 已依赖 provider，依赖方向不变 |
| Todo 契约（`TodoStatus` / `TodoItem` / 四个 args-result） | `pony-protocol::todo` | 原地保留 | 纯数据，属 L0 正当职责 |
| Todo 进程内存储（`TODO_STORE` + `todo_write` / `todo_list`） | `pony-protocol::todo` | `pony-storage::todo` | 与其余会话状态同层；`pony-storage` 已依赖 protocol |
| 预算缓存（`BUDGET_USD_BITS` + `set_budget_usd` / `budget_usd`） | `pony-protocol::cost` | `pony-storage::cost_budget` | 宿主注入的配置缓存，与 `usage_governance` 同层 |
| 对外路径 `agent::todo::*` / `agent::cost::*` | 直接再导出 protocol | 聚合再导出（`pony_storage::todo`、新增 `crates/pony-agent-core/src/agent/cost.rs`） | 20+ 调用点零改动，避免路径漂移 |

配套收窄：`crates/pony-protocol/Cargo.toml` 的 `tokio` 特性从 `rt, rt-multi-thread, sync` 收到 `sync`
（仅 `event_bus.rs` 的 `tokio::sync::broadcast` 仍需它）；`dirs` 特性面未动（见 Consequences）。

## Alternatives considered

- **A：按归属迁移（本决策）**。删掉三方各自的散落状态，L0 回到纯契约。代价是新增 3 个文件、
  1 个聚合模块，以及 `clippy` 棘轮因文件路径变化重新对表。
- **B：把 `pony-protocol` 整个合并回 `pony-agent-core`**。能一次性消灭跨 crate 桥接问题，但落选：
  会摧毁 10-crate 拆分带来的叶子 crate 增量编译收益（上游 ADR 已量化），且与既有分层决策冲突。
- **C：只把 `tokio` 特性收窄、状态原样保留**。改动最小且零测试风险，但落选：收窄特性只解决了
  「依赖声明」，`TODO_STORE` / `BUDGET_USD_BITS` 仍是进程级全局可变状态，并行测试互染的根因没动，
  等于用编译期门面掩盖运行期耦合。

## Consequences

- **正向**：L0 `pony-protocol` 不再声明 `rt`/`rt-multi-thread`；`todo` 与预算状态迁入 storage 后，
  三个域都能被单进程内并行测试（新增的 `pony-storage::todo` / `cost_budget` 各带等价断言，
  含「空内容拒绝」「整表替换」「非法预算视为未设置」三条迁移前语义的锁定）。
- **正向（可验证）**：`bash scripts/cargo-lane.sh check --workspace --all-targets` 与
  `nextest run -p pony-protocol -p pony-storage -p pony-provider -p pony-tools` 全绿（1184 tests passed）；
  `npm run rust:lint` 无新增债（`runtime_helper` 三条新 lint 全部按代码修掉，未抬基线）。
- **负向/未完成**：`pony-protocol` 仍依赖 `dirs`（`sqlite_paths` / `workspace_types` /
  `model_preferences` 三处路径解析）；子批 2（8 处 `OnceLock` 改显式 DI）与子批 3
  （移除 `ensure_runtime_bridges()` 与库级 `MiMalloc`）**未做**，仍留在
  [2026-12-05-protocol-remove-oncelock-service-locators-and-di.md](../../architecture/2026-12-05-protocol-remove-oncelock-service-locators-and-di.md)
  的 `proposed/` 里，进度见 `backlog:B1795831358054`。
- **靠 review**：`#[expect(missing_debug_implementations)]` 与 `#[expect(clippy::expect_used)]`
  两处刻意豁免的理由是否成立，属语义判断，无机械判据。

## Reintroduction conditions

把上述被移出 L0 的东西装回 `pony-protocol` 需要**同时**满足：

1. **运行时**：出现「不依赖 `pony-provider` 的第三方消费者需要用 L0 在无 reactor 线程上跑 future」
   的真实需求（即有仓外 crate 只依赖 `pony-protocol` 就完成异步调度）。仅「图方便」不构成条件——
   届时更应让该消费者依赖 provider，而不是把运行态塞回协议层。
2. **todo / budget 状态**：出现「`pony-storage` 不可用但需要管理 todo 或预算」的场景（如把协议层
   单独编进一个无 storage 的嵌入式宿主）。若真出现，优先在那一层新建状态持有者并注入，
   仍不应回到 L0 全局静态量——L0 无运行态是分层承诺，不是可选项。
3. **门禁证据**：任何装回都必须同时提供 `crates/pony-protocol/Cargo.toml` 不再持有
   `rt`/`rt-multi-thread` 特性的反向证明失效说明，并重跑 `npm run rust:lint` 与
   `nextest run -p pony-protocol`，否则按「门禁被绕过」处理。

## Addendum：库级 `#[global_allocator]` 下移到可执行入口（同批子批 3 部分）

同一次批准（`backlog:B1795831358054`）还包含「移除库级分配器绑定」，本批一并落地：

- **迁移**：`crates/pony-agent-core/src/lib.rs` 的 `#[global_allocator] static GLOBAL: MiMalloc`
  下移到三个可执行入口 —— `crates/pony-tui/src/main.rs`、`crates/pony-cli/src/main.rs`、
  `src-tauri/src/main.rs`，并各自保留「为什么选 mimalloc」的实测理由注释（原注释逐条搬运，
  不改口径）。`mimalloc` 依赖同步从 `pony-agent-core` 移到这三个 crate。
- **理由**：库 crate 声明 `#[global_allocator]` 会把分配器选择**强加给所有链接方**（含集成测试、
  examples 与嵌入宿主），而分配器是进程级决策，归属只能是二进制入口。这也是 `Cargo.toml`
  层面可机械检查的边界：`pony-agent-core` 现在连 `mimalloc` 依赖都不再持有。
- **未做**：`ensure_runtime_bridges()` 与 8 处 `OnceLock` 服务定位器的显式 DI 反转仍属子批 2，
  未在本批改动。
- **验证**：`cargo check --workspace --all-targets` 0；`nextest -p pony-tui -p pony-cli` 810 passed；
  `npm run rust:lint` 无新增债；`npm run size:check` 0 new violation。
