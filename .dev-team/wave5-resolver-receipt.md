# Wave 5 · Resolver 收据（C3 会话级模型选择接线）

分支：`feat/session-model-selection`　日期：2026-12-15

## 结论

C3 失败项已转绿：`c3_session_pending_is_used_when_no_explicit_model` 从 `left: "m-registry-default" right: "m-y"` 变为 **ok**。会话级选择真正进入生产解析路径，「切了模型不生效」已闭环。

## 改动（3 个文件，均在写域内）

| 文件 | 改动 |
|---|---|
| `crates/pony-agent-core/src/agent/runtime/mod.rs` | 新增字段 `model_selection: Option<Arc<SessionModelSelectionRegistry>>`（构造处 `None`）+ setter `set_model_selection_registry`，紧邻 `set_graph_run_store` |
| `crates/pony-agent-core/src/agent/control_plane/mod.rs` | `build()` 中先建唯一 `Arc`、注入 runtime，再交给 `HostControlPlane` 构造字面量（同一个 `Arc`，两处不各建一份） |
| `crates/pony-agent-core/src/agent/runtime/tool_exec.rs` | 新增 `resolve_provider_for_session(session_id, provider_id, model_id, reasoning_effort)`；`resolve_provider(&TurnInput)` 改调它 |

未改任何测试文件，未新增 `#[ignore]`，未删断言。

## 显式分支等价性

**仍逐字等价。** 判定口径是 `provider_id.is_some() || model_id.is_some()`：只要任一为 `Some`，就直接走原来的 `resolve_provider_for(provider_id, model_id, reasoning_effort)`，会话级选择**完全不参与**（`session_selection` 被强制置 `None`）。`c3_explicit_model_id_wins_over_session_pending` 保持 ok，锁住了这条。

## 会话级分支生效条件（四条同时满足）

1. `provider_id` 与 `model_id` **都**为 `None`；
2. runtime 已接线（`model_selection` 为 `Some`，控制面构建路径必然接线；子智能体/队友独立 runtime 未接线 ⇒ 行为零变更）；
3. `session_id` 有值；
4. `registry.current(session_id)` 命中（未记录 ⇒ `None`，回落注册表默认，与今日一致）。

命中后 `reasoning_effort` 取会话级选择的强度；未命中则沿用入参。因第 1 条已保证入参为 `None`，两者不会互相覆盖。

## 验证命令与退出码

| 命令 | exit | 关键输出 |
|---|---|---|
| `bash scripts/cargo-lane.sh test -p pony-agent-core --lib model_selection` | **0** | `11 passed; 0 failed`（含 C3 两条） |
| `bash scripts/cargo-lane.sh test -p pony-agent-core --lib` | **0** | `598 passed; 0 failed; 0 ignored` |
| `bash scripts/cargo-lane.sh check --workspace --all-targets` | **0** | `Finished dev profile`（仅一条既有 dead_code 警告：`tests/skill_invocation_alias_conflict.rs` 的 `TempWorkspace::path`，与本次改动无关） |

补充回归（确认未波及邻近面）：

| 命令 | exit | 输出 |
|---|---|---|
| `bash scripts/cargo-lane.sh test -p pony-protocol --test model_selection` | **0** | `8 passed` |
| `bash scripts/cargo-lane.sh test -p pony-tui --test tui_suite model_selection` | **0** | `2 passed` |
| `npm run rust:lint` | **0** | `新增/恶化 0`，PASS |

## 其它测试受影响情况

无。`--lib` 全量 598 条全绿，协议层 8 条、TUI 2 条全绿。clippy 棘轮无新增债（首轮曾因 `ReasoningEffort` 是 `Copy` 却调 `.clone()` 触发 `clone_on_copy` 1 处上涨，已改为直接取用，复跑归零）。

## 附带说明

`resolve_provider_for_session` 保留为独立方法而非直接内联，是因为它需要 `session_id` 而 `resolve_provider_for` 的签名（被 `turn_prep.rs` 的换手链调用）不该被扩大——保持既有调用点零改动。
