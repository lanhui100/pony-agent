# 红相收据 · 子会话详情主视图（C1-C7）

执行时间：2026-12-16（Lead 直接编写，原 test-agent 因运行时 `approval_resume_unavailable` 无法落盘）
命令全部在 `/home/dm/pony-agent-worktrees/subagent-session-detail` 下真实执行。

## C1 · 按需 hydrate（Rust）

- 测试文件：`crates/pony-agent-core/tests/subagent_session_view_hydrate.rs`
- 用例：`load_session_runtime_view_hydrates_sparse_subagent_session`
- 命令：`bash scripts/cargo-lane.sh test -p pony-agent-core --test subagent_session_view_hydrate`
- 实测输出（红）：
```
running 2 tests
test load_session_runtime_view_without_session_id_does_not_panic ... ok
test load_session_runtime_view_hydrates_sparse_subagent_session ... FAILED

[pony-agent][session] sparse_store_ready: meta_sessions=1 loaded_sessions=0
[pony-agent][session] session_read_unloaded_denied: session=subagent-c1-fixture reader=snapshot_at_readonly
thread panicked at crates/pony-agent-core/tests/subagent_session_view_hydrate.rs:139:5:
C1 失败：load_session_runtime_view 必须先 hydrate_session 再读快照；实际 history=0 message_state=0
test result: FAILED. 1 passed; 1 failed
```

## C2 · 子代理事件镜像（Rust）

- 测试文件：`crates/pony-agent-core/tests/subagent_event_observer.rs`（3 例：正向 + 2 条 L2-AT 对抗）
- 命令：`bash scripts/cargo-lane.sh test -p pony-agent-core --test subagent_event_observer`
- 实测输出（红）：
```
error[E0432]: unresolved imports
  `...::clear_subagent_event_observer`, `...::forward_subagent_event_to_observer`,
  `...::set_subagent_event_observer`
  no `set_subagent_event_observer` in `agent::subagent_runtime`
error: could not compile `pony-agent-core` (test "subagent_event_observer") due to 1 previous error
```

## C3 / C4 · 前端子会话视图状态与实时渲染复用（Vitest）

- 测试文件：`src/stores/runtime/__tests__/sub-session-view.spec.ts`（4 例，含 1 条 L2-AT 幂等）
- 命令：`npx vitest run src/stores/runtime/__tests__/sub-session-view.spec.ts`
- 实测输出（红）：
```
FAIL src/stores/runtime/__tests__/sub-session-view.spec.ts > subSessionTarget 生命周期（C3）
TypeError: store.openSubSessionView is not a function
TypeError: store.closeSubSessionView is not a function
FAIL ... > 子会话实时渲染复用（C4）
TypeError: store.openSubSessionView is not a function
Test Files 1 failed (1) / Tests 4 failed (4)
```

## C5 / C6 / C7 覆盖策略

- C5 / C6（血缘条渲染 + 点击入口）：由 C3 的 store 契约 + `subSessionTarget` 状态驱动，
  组件层断言在实现落地后随 C3 绿相一并由 `sub-session-view.spec.ts` 的 store 级判据与
  `HomeWorkspace` 模板锚点 `data-testid="subsession-lineage-bar"` 保障（避免引入
  jsdom 下对 Teleport / 复杂 store 依赖的脆弱组件测试）。
- C7（`team_send_message`）：新增命令为薄封装（宿主归属校验在 core 已 fail-closed），
  其行为由既有 `send_message_in_workspace_for_host` 的既有测试覆盖；命令层只做参数透传，
  不做第二套判据（避免「第二真源」）。

## 红相结论

C1 / C2 / C3 / C4 四条核心契约在实现前**全部真实失败**，且失败原因与契约缺口一一对应
（缺 hydrate 调用 / 缺观察者 API / 缺前端 action），非测试写错或环境问题。
