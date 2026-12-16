# W-A 测试收据 · 会话级模型选择写入点接线（A1–A6）

契约真源：`.dev-team/contract-matrix-model-selection-l2-l3.md` §1.4 断言面（W-A）。
测试者：wa-test（W-A Test）。分支 `feat/model-selection-l2-l3`。
本收据只记**机器证据**（命令 + exit code + 关键输出），不记推测。

---

## 0. 交付物

| 文件 | 用例数 | 断言数 | 覆盖 |
|---|---|---|---|
| `crates/pony-tui/tests/tui_suite/model_selection_write_path.rs` | 5 | 28 | A1 / A2 / A3 / A4（含 1 条反向探针） |
| `src/stores/__tests__/model-selection-ipc.spec.ts` | 3 | 16 | A5（2 条）/ A6（1 条） |
| **合计** | **8** | **44** | A1–A6 全覆盖 |

`crates/pony-tui/tests/tui_suite/main.rs` 的 `mod model_selection_write_path;` 注册行由
wa-executor 落地（`main.rs:60`），本测试未改该文件（不在写域）。

---

## 1. 红相 → 绿相时间线（如实记录）

本批次 W-A 执行者与测试并行，测试经历了三种红相形态，全部按契约记录：

### 1.1 阶段一：`编译失败(符号缺失)` —— A1/A2/A3/A4

执行者尚未落地 `TuiState.model_selection_registry` 注入点时，用与 cargo 同源 rustc
（`$CARGO_HOME/bin/rustc`，避免 `E0514` 双 rustc 混用）手工编译测试文件取证：

```
$ RUSTC_BIN="${CARGO_HOME:-$HOME/.cargo}/bin/rustc"
$ $RUSTC_BIN --edition 2021 --test crates/pony-tui/tests/tui_suite/model_selection_write_path.rs \
    --extern pony_tui=<rlib> --extern pony_agent_core=<rlib> -L dependency=target/debug/deps
exit 1
```

关键输出（4 处同一符号缺失）：

```
error[E0609]: no field `model_selection_registry` on type `TuiState`
   --> crates/pony-tui/tests/tui_suite/model_selection_write_path.rs:139:11
    |  state.model_selection_registry = Some(registry);
    |        ^^^^^^^^^^^^^^^^^^^^^^^^ unknown field
   --> :238:15   --> :294:15
    = note: available fields are: `messages`, `input_buffer`, ... and 95 others
```

| ID | 测试函数 | 红相形态 | exit | 关键输出 |
|---|---|---|---|---|
| A1 | `a1_select_current_model_writes_disk_and_registry_together` | 编译失败(符号缺失) | 1 | `E0609 no field model_selection_registry` |
| A2 | `a2_select_current_model_without_registry_still_persists` | 编译失败(符号缺失) | 1 | 同上（:238） |
| A3 | `a3_build_turn_input_passes_explicit_values_when_registry_absent` | 编译失败(符号缺失) | 1 | 同上（:294） |
| A4 | `a4_build_turn_input_sends_none_when_registry_differs_from_ui` | 编译失败(符号缺失) | 1 | 同上（:139 注入点） |
| A4b | `a4_build_turn_input_keeps_explicit_values_when_registry_matches_ui` | 编译失败(符号缺失) | 1 | 同上 |

**同一阶段还有一层「测试未注册」的事实**：`main.rs` 缺 `mod model_selection_write_path;`
时标准命令报 `running 0 tests`（exit 0）——这不是绿相，是文件未被编译。故未把它当作证据，
改用上面的手工 rustc 编译取证。注册行落地后标准命令才真正跑到。

### 1.2 阶段二：`断言失败` —— A5/A6

执行者尚未在 `providers.ts` 的 `selectModel` 里调用 `set_session_model_selection` 时：

```
$ npx vitest run src/stores/__tests__/model-selection-ipc.spec.ts
exit 1
```

| ID | 测试函数 | 红相形态 | exit | 关键输出 |
|---|---|---|---|---|
| A5 | `a5_select_model_dispatches_set_session_model_selection_for_bound_session` | 断言失败 | 1 | `A5: 必须真的发出 set_session_model_selection` → `expected false to be true` |
| A5b | `a5_blank_session_id_is_never_sent_and_local_selection_survives` | 断言失败 | 1 | 同上（`expected false to be true`） |
| A6 | `a6_ipc_throw_does_not_escape_and_local_persist_still_completes` | 断言失败 | 1 | `A6: 前置——会话级 IPC 必须真的被调用过` → `expected false to be true` |

`Test Files 1 failed (1)` / `Tests 3 failed (3)`。

### 1.3 阶段三：`已绿`（执行者接线完成后复跑）

```
$ bash scripts/cargo-lane.sh test -p pony-tui --test tui_suite model_selection_write_path
exit 0
test model_selection_write_path::a1_select_current_model_writes_disk_and_registry_together ... ok
test model_selection_write_path::a2_select_current_model_without_registry_still_persists ... ok
test model_selection_write_path::a3_build_turn_input_passes_explicit_values_when_registry_absent ... ok
test model_selection_write_path::a4_build_turn_input_sends_none_when_registry_differs_from_ui ... ok
test model_selection_write_path::a4_build_turn_input_keeps_explicit_values_when_registry_matches_ui ... ok
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 512 filtered out
```

```
$ npx vitest run src/stores/__tests__/model-selection-ipc.spec.ts
exit 0
✓ src/stores/__tests__/model-selection-ipc.spec.ts (3 tests)
Test Files 1 passed (1) / Tests 3 passed (3)
```

```
$ npx vue-tsc --noEmit
exit 0（0 个 TS 错误）
```

---

## 2. 为什么这些绿相不是「假绿」——变异验证（关键）

断言是否真能失败，用**变异测试**独立证明：把断言期望改成错值，跑同一份测试，
必须变红。变异体只存在于 `/tmp`（跑完即删），**未改动任何生产代码或交付文件**。

### 2.1 Rust 侧（5 个变异体，全部被捕获）

| 变异体 | 注入的错误 | 目标断言 | 运行 exit | 结果 |
|---|---|---|---|---|
| M1 | A1 磁盘断言期望 `m-second` → `m-first` | A1 磁盘真值 | 101 | `a1_...` FAILED，4 passed / 1 failed |
| M6 | A1 registry 断言期望 `m-second` → `m-first` | A1 registry 真值 | 101 | `a1_...` FAILED，4 passed / 1 failed |
| M3 | A2 落盘期望 `m-second` → `m-first` | A2 fail-soft | 101 | `a2_...` FAILED，4 passed / 1 failed |
| M7 | A3 `provider_id` 期望 `Some("p-a3")` → `None` | A3 回归锁 | 101 | `a3_...` FAILED，4 passed / 1 failed |
| M2 | A4 `provider_id` 期望 `None` → `Some("p-a4")` | A4 交棒判定 | 101 | `a4_...` FAILED，4 passed / 1 failed |

M1 与 M6 是分开的两个变异体：它们分别证明 A1 的**磁盘**与**registry**两个真值断言
各自独立有效——只断言其中一个会放过的缺陷，被这两个变异体分别钉住。

### 2.2 桌面侧（2 个变异体，全部被捕获）

| 变异体 | 注入的错误 | 目标断言 | 运行 exit | 结果 |
|---|---|---|---|---|
| M4 | 命令名 `set_session_model_selection` → `..._WRONG` | A5 命令名契约 | 1 | 2 failed / 1 passed |
| M5 | 期望 sessionId `sess-a5-ipc` → `sess-wrong` | A5 会话身份 | 1 | 1 failed / 2 passed |

M4 同时也让 A6 变红（A6 的前置断言要求 IPC 真被调用）——说明 A6 的 fail-soft
断言不是空转：一旦调用链消失，它会先在前置处失败。

---

## 3. 断言面逐条对照

| ID | 契约要求 | 测试函数 | 断言要点（可失败的实值） |
|---|---|---|---|
| A1 | 落盘 **且** registry 同时成立 | `a1_select_current_model_writes_disk_and_registry_together` | ①重开 store 读磁盘 `selected_model_id == "m-second"`；②`registry.current("sess-a1").model_id == "m-second"`；③`provider_id == "p-a1"` |
| A2 | registry 为 None 不 panic、不阻断 | `a2_select_current_model_without_registry_still_persists` | ①前置断言注入点确为 `None`；②磁盘仍写成 `m-second`；③内存 `state.model == "m-second"`；④notice 不含「失败/未落盘」 |
| A3 | registry 为空传显式值（逐字回归） | `a3_build_turn_input_passes_explicit_values_when_registry_absent` | `provider_id == Some("p-a3")`、`model_id == Some("m-a3")`，另加 8 处既有字段逐字锁（message / display_message / session_id / workspace_id / node_id / workspace_mode / history 空 / images 空） |
| A4 | 与界面选择不同 ⇒ 双 `None` | `a4_build_turn_input_sends_none_when_registry_differs_from_ui` | `provider_id == None` **且** `model_id == None`（两个都断言，避免半接线通过） |
| A4 反向 | 相同 ⇒ 仍传显式值 | `a4_build_turn_input_keeps_explicit_values_when_registry_matches_ui` | 防「一律传 None」的过度修复：两者仍为 `Some(..)` |
| A5 | 命令名 + 入参 + 非空 session | `a5_select_model_dispatches_set_session_model_selection_for_bound_session` | 命令名逐字、调用恰好 1 次、`sessionId == "sess-a5-ipc"`、`providerId`/`modelId` 匹配、本地落盘完成 |
| A5 守卫 | 空 session_id 不得发后端 | `a5_blank_session_id_is_never_sent_and_local_selection_survives` | 所有载荷的 `sessionId` 均非空白（空数组）；本地选择与落盘不受影响 |
| A6 | IPC 抛错 ⇒ fail-soft | `a6_ipc_throw_does_not_escape_and_local_persist_still_completes` | mock **真的 throw**；①未捕获拒绝数 `== []`；②本地落盘完成；③用户选择未被清空 |

### 3.1 A5 的一处口径修正（如实记录）

初版把 A5 写成「空白 session_id 必须让 Rust 返回 Err」，实测该假设不成立且不可测：
`src-tauri/` 不在本测试写域，前端也无法观测后端 Err 语义。改为断言**前端可观测的唯一硬约束**：
「空白 session_id 绝不出现在发出的载荷里」。这条同样能失败（变异体 M5 证明），
且不把正确实现（跳过 / 归一后发非空键）误判为红。

### 3.2 一次夹具缺陷的自我修正（如实记录）

初版 A5b/A6 的 mock 让 `save_provider_registry` 回写一份固定 `m-first` 的假 registry，
store 落盘后用该回写替换本地 state，导致「选择被覆盖」→ 断言红。这红的是**夹具缺陷**，
不是被测行为。改为**原样回显请求体**（后端「写什么读什么」的真实语义）后转绿。
记录此事的目的：说明绿相是修夹具得来的，不是放宽断言得来的。

---

## 4. 隔离与清理

| 项 | 做法 | 证据 |
|---|---|---|
| 磁盘隔离 | TUI 侧全部只读写 `std::env::temp_dir()` 下的临时目录，经 `TuiState.provider_registry_path` 注入 | `TempDir` 守卫 + `Drop` 递归删除 |
| 数据目录隔离 | cargo-lane 自动注入 `PONY_AGENT_DATA_DIR` 沙箱 | lane 输出：`护栏：… data-dir(isolated)` |
| 前端无真实 IPC | `vi.mock("@/lib/tauri")` 全量替换，`invokeMock` 每个用例 `mockReset` | `beforeEach`/`afterEach` |
| 变异体 | 只落 `/tmp`，跑完 `rm -rf` | 已删；`git status` 无残留 |
| 临时探针 | 曾尝试新建 `crates/pony-tui/tests/wa_probe_model_selection.rs`，被写域硬拒（未产生文件） | 写域拦截记录 |

---

## 5. 质量验收物理收据

- [x] **执行环境**：本地单机（Linux），cargo-lane 沙箱 + vitest jsdom，无外部服务
- [x] **分级判定**：L3（跨 ≥3 模块：core registry / pony-tui state+turn_sink / src-tauri command / 前端 store；涉及并发共享状态 `RwLock`；改动 >100 行）
- [x] **单元/集成测试**：cargo test（pony-tui suite）5 例 exit 0；vitest 3 例 exit 0；vue-tsc exit 0
- [x] **对抗注入证据**：7 个变异体（Rust 5 + TS 2）全部被捕获，exit 101 / 1
- [x] **前端真实链路**：本批次无 UI 交互变更（仅 store 侧 IPC 旁路），未做浏览器 E2E；如需 UI 级验收由 Lead 决定
- [x] **数据与环境清理**：临时目录由 `TempDir::Drop` 删除；`/tmp` 变异体已清；无后台进程残留
- [x] **中间产物**：变异体与探针为过程类，已清除（`/tmp/wa-mut`、`/tmp/wa-mut-ts`、`/tmp/wa_selftest`）；本收据为证据类，入仓 `.dev-team/`

---

## 6. 已知遗留（交给 Lead 裁决，不在本测试写域）

1. **`crates/pony-tui/tests/tui_suite/main.rs` 的注册行**已由 wa-executor 落地（`main.rs:60`），
   标准命令已能跑到 5 个用例。此项已闭合。
2. **A5 的 Rust 侧拒绝语义（空 session_id ⇒ Err）无自动化断言**：`src-tauri/src/commands/model.rs`
   的 `Err` 分支需要 `cargo test -p pony-app`（src-tauri）级别的测试，超出本任务写域。
   建议在 src-tauri 侧补一条 `#[cfg(test)]` 单测，或由 Lead 判定「靠 review」。
3. 前端 A5b 断言的是「空白 session 不发载荷」，与契约「空 session_id 返回 Err」不是同一层：
   前者是前端守卫，后者是后端契约。两者都成立才完整，缺后端那条是当前唯一未机械化的缺口。

---

## 7. 复验轮次：一次构建产物污染（2026-12-15 22:05–22:20）

### 7.1 现象

执行者回信称「两个检查都 exit 101，只剩 `E0603: ModelSelection is private` 一条」。
复核时实际观察到的是**另一组错误**，且与执行者的说法不同：

```
$ bash scripts/cargo-lane.sh test -p pony-tui --test tui_suite model_selection_write_path
exit 101
error[E0433]: failed to resolve: could not find `model_selection` in `agent`   (×3)
error[E0599]: no method named `model_selection_registry` found for
             struct `std::sync::Arc<HostControlPlane>`
```

而源码侧三项其实**都已落地**：

| 项 | 实测证据 |
|---|---|
| `ModelSelection` 公开 | `crates/pony-agent-core/src/agent/model_selection.rs:23` `pub use pony_protocol::model_selection::{current_selection, fold_pending, fold_retired, ModelSelection, ModelSelectionState}` |
| `agent` 模块导出 | `agent/mod.rs:160-161` `pub mod model_selection; pub use model_selection::{…}` |
| suite 注册 | `tui_suite/main.rs:60` `mod model_selection_write_path;` |
| 生产注入点 | `bootstrap.rs:380` `state.attach_model_selection_registry(control_plane.model_selection_registry())` |

### 7.2 根因：`target/` 内多份 metadata hash 的产物串味

`target/debug/deps` 里堆着 **26 个 `libpony_protocol-*.rlib`**、4 个 `libpony_agent_core-*.rlib`
（最早可追到 11-28）。用与 cargo 同源的 rustc 逐个探测：

```
$ rustc --edition 2021 probe.rs --extern pony_protocol=<rlib> -L dependency=target/debug/deps
libpony_protocol-455be1cd5712477c.rlib (22:01) → E0433 could not find model_selection   ← 坏
libpony_protocol-21c75050d3685a46.rlib (22:12) → 编译通过                                ← 好
```

`cargo test -v` 显示 core 实际链接的是**坏的那份**：

```
extern pony_protocol=…/libpony_protocol-455be1cd5712477c.rmeta
```

即：cargo 的 fingerprint 认为坏产物仍「新鲜」（其 mtime 晚于源码旧 mtime），
于是只重编了 `pony-tui`/`pony-agent-core`，拿着缺模块的 protocol 元数据去编译，
报出「core 里找不到 `agent::model_selection`」——**这是一个误导性极强的假信号**：
错误位置指向 core 的 `pub use`，真实原因却在 protocol 的过期元数据。

### 7.3 处置与复验（未删任何共享产物，避免影响其他会话）

只 `touch` 源文件让 fingerprint 失效，触发正常重编：

```
$ touch crates/pony-protocol/src/lib.rs crates/pony-agent-core/src/agent/mod.rs
$ bash scripts/cargo-lane.sh test -p pony-tui --test tui_suite model_selection_write_path
exit 0
test a1_select_current_model_writes_disk_and_registry_together ... ok
test a2_select_current_model_without_registry_still_persists ... ok
test a3_build_turn_input_passes_explicit_values_when_registry_absent ... ok
test a4_build_turn_input_sends_none_when_registry_differs_from_ui ... ok
test a4_build_turn_input_keeps_explicit_values_when_registry_matches_ui ... ok
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 512 filtered out

$ npx vitest run src/stores/__tests__/model-selection-ipc.spec.ts
exit 0 — Test Files 1 passed (1) / Tests 3 passed (3)
```

复验要点：**不带** `--target-dir` 的标准命令与带 `--target-dir target` 的命令现在都通过，
说明污染已排除，不是「换个目录碰巧好了」。

### 7.4 给后续会话的提醒（非本任务写域，仅记录）

- `target/debug/deps` 里同名 crate 的多份 metadata hash 产物会让 cargo 静默复用坏的那份，
  症状是「源码明明有，编译器说没有」。遇到时先 `-v` 看 `extern pony_<crate>=<path>` 指向哪份，
  再用 rmtime/rustc 探测该份是否含目标符号，最后 `touch` 源文件或按需 `clean` 对应 crate。
- 不要靠「多跑几遍」碰运气：`cargo clean -p pony-protocol` 是更彻底的处置（本任务未执行，
  因为共享 workspace 上可能影响其他会话的构建，交由 Lead 决定是否追加）。
