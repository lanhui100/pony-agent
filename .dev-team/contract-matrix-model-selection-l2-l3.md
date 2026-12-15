# 写入点接线 + L2 hop 重解析 + L3 连续性 契约矩阵（批次 model-selection-l2-l3）

> 状态：契约冻结。Owner：Protocol Agent。Lead 2026-12-15 裁决。
> 承接：`df4ae8fe`（L1 状态容器 + 读路径 + L4 per-call 归因）。
> 对标：`deepseek-harness` 的「applies at the next step」语义。

## 0. 三波划分（每波独立验收、独立提交）

| 波次 | 内容 | 前置 |
|---|---|---|
| **W-A** | 写入点接线（TUI + 桌面 IPC）→ `set_pending` 有生产调用方 | 无 |
| **W-B** | L2：hop 边界重解析 + `record_used` 退休 | W-A |
| **W-C** | L3：notice / 窗口收缩 / 强度降级 | W-B |

**硬纪律**：每波结束后必须从 HEAD 导出干净树跑 `cargo check --workspace --all-targets`，
exit 0 才进入下一波。上批次教训：工作区能编 ≠ 提交自洽。

## 1. W-A：写入点接线

### 1.1 语义

```
用户切换模型
  ├─ 落盘 providers.json 的 selected_model_id（用户级偏好，已有）
  └─ 写会话级 registry.pending（本次新增）← 「已选未用」
```

两处都必须成功才算切换完整。落盘失败要提示（已有）；registry 写入失败 **fail-soft**
（下一跳不会切换，但用户选择没丢，因为已落盘）。

### 1.2 签名清单

| 位置 | 内容 |
|---|---|
| `crates/pony-tui/src/tui/state.rs` | `select_current_model` 在 `save_view` 成功后追加 `model_selection_registry.set_pending(session_id, ModelSelection{...})`。registry 句柄经 `TuiState` 持有（新增字段 + 构造注入）。 |
| `crates/pony-tui/src/tui/runtime_bridge/turn_sink.rs` | `build_turn_input` 改为：**会话级 selection 与界面当前选择一致时仍传显式值**（保持既有行为），不一致时传 `None` 让会话级分支接管。**这是 L2 生效的关键**——见 §1.3。 |
| `src-tauri/src/commands/model.rs` | **NEW** `#[tauri::command] set_session_model_selection(state, session_id, provider_id, model_id, reasoning_effort) -> Result<(), String>` |
| `src-tauri/src/lib.rs` | 注册上述命令 |
| `src/stores/providers.ts` | `selectModel` 落盘后 fail-soft 调用 `set_session_model_selection` |
| `src/types/provider.ts` | 若需要，补请求/响应类型 |

### 1.3 `build_turn_input` 的判定（关键设计）

**问题**：今天 TUI 恒传 `Some(provider_id)/Some(model_id)`，导致 `resolve_provider_for_session`
的会话级分支永远被显式值短路，L2 无从生效。

**方案**：不是简单改成 `None`（那会改变首跳行为，有回归风险），而是：

```
如果 registry.current(session_id) 存在 且 与界面当前选择不同
   ⇒ 传 None（交给会话级分支，实现「下一跳切换」）
否则
   ⇒ 传显式值（逐字保持既有行为，零回归）
```

这样：用户没切过 ⇒ 行为完全不变；用户切了 ⇒ 下一跳走新模型。

### 1.4 断言面（W-A）

| ID | 断言 |
|---|---|
| A1 | TUI `select_current_model` 后：`providers.json` 的 `selected_model_id` 已更新 **且** `registry.current(session_id)` 的 `model_id` 等于新模型。两者必须同时成立。 |
| A2 | 落盘成功但 registry 未接线（`None`）时，不 panic、不阻断，仅日志。 |
| A3 | `build_turn_input`：registry 为空 ⇒ 传显式值（逐字等价既有行为，回归锁）。 |
| A4 | `build_turn_input`：registry.current 与界面选择**不同** ⇒ `provider_id`/`model_id` 均为 `None`。 |
| A5 | 桌面 `set_session_model_selection` 命令：合法入参写入 registry；空 session_id 返回 Err 不写入。 |
| A6 | 桌面 `selectModel` 在 IPC 失败时不抛错、本地落盘仍完成（fail-soft）。 |

## 2. W-B：L2 hop 边界重解析

### 2.1 语义

```
turn 开始 ── hop 1 ──→ 请求发出 → record_used(pending→last_used)
                │
                ├─ 用户此刻切模型（写 pending）
                │
             hop 2 开头：检测 pending 存在
                ├─ 重解析 provider（可能换协议族/端点/凭证）
                ├─ 跨协议族 ⇒ 重建 native transcript
                └─ 请求发出 → record_used
```

### 2.2 插入点

`crates/pony-agent-core/src/agent/runtime/turn_stream.rs:710` 的 `loop {` 开头（hop 边界）。
`PreparedTurn.provider` 是**值**（`turn_flow.rs:39`），可整体替换（`run_initial_once` 已持有
`&mut PreparedTurn`）。

### 2.3 签名清单

| 位置 | 内容 |
|---|---|
| `crates/pony-agent-core/src/agent/runtime/turn_stream.rs` | hop 循环开头新增 `retire_and_maybe_rebind_provider(...)`：<br>① `registry.current(session)` 存在且与当前 provider 身份不同 ⇒ 重解析；<br>② 协议族变化 ⇒ 重建 native transcript；<br>③ 记录 `ProviderFailoverLikeEvent` 或等效事件（模型切换可观测）；<br>④ 请求成功发出后 `record_used` |
| `crates/pony-agent-core/src/agent/runtime/turn_prep.rs` | 抽 `rebind_provider_for_selection(prepared: &mut PreparedTurn, selection: &ModelSelection) -> Result<(), String>`：只重建 provider 相关字段（`provider` / `tools` / `planning_request`），**不重跑检索/技能**（开销与副作用都要避免） |
| `crates/pony-agent-core/src/agent/turn_prompt_content.rs` | 复用现有 `native_messages_from_provider_input`，不新增实现 |
| `crates/pony-protocol/src/provider_types.rs` | 如需事件类型，additive 增；复用 `ModelSelectionChanged` |

### 2.4 跨协议族判定

```
was_native = old_provider.requires_provider_native_tool_flow()
now_native = new_provider.requires_provider_native_tool_flow()
if was_native != now_native || old_provider.model() != new_provider.model()
   ⇒ 重建 native transcript（native_messages_from_provider_input）
```

**风险**：不做重建会静默丢工具调用历史。这是本波最难的一步。

### 2.5 断言面（W-B）

| ID | 断言 |
|---|---|
| B1 | **真·下一跳生效**：回环 HTTP 服务捕获出站请求体。hop 1 用 `m-a`，hop 1 结束后写 pending `m-b`，hop 2 的请求体 `model` 必须是 `m-b`。 |
| B2 | **显式优先不变**：`TurnInput` 带显式 `model_id` 时，即使 pending 存在，hop 2 仍用显式值（不重解析）。 |
| B3 | **退休机制**：请求成功发出后 pending 清空、last_used 更新；同一 selection 不会重复触发重解析。 |
| B4 | **协议族切换重建**：从 openai 族切到 anthropic 族，工具调用历史不丢（断言重建后的 messages 含此前的 tool_call/tool_result）。 |
| B5 | **重解析失败不炸 turn**：新 provider 解析失败（如凭证缺失）⇒ 保留旧 provider 继续，记 warn，turn 不中断。 |
| B6 | 无 pending 时 hop 2 行为与今天逐字等价（零回归锁）。 |

### 2.6 对抗注入（W-B）

| ID | 注入 |
|---|---|
| BA1 | pending 指向不存在的 provider ⇒ 重解析必须失败并回退旧 provider，不得 panic。 |
| BA2 | 连续切换 3 次（hop2→m-b, hop3→m-c, hop4→m-d）⇒ 每跳都用对应模型，不串。 |
| BA3 | pending 与 last_used 相同 ⇒ 不触发无谓重解析（避免每跳重建的开销）。 |

## 3. W-C：L3 跨模型连续性

### 3.1 三件事

| 项 | 语义 | 落点 |
|---|---|---|
| **notice** | 切换时向用户发一条系统消息「下一条消息使用 <model>」 | 复用既有 system notice 通道（与「已切换模型」提示同一路径） |
| **窗口收缩** | 新模型 `context_window_tokens()` 更小时，按新窗口重新裁剪历史 | `agent/context_window.rs` 的既有 `truncate_native_messages` / `trim_turn_history_to_turn_boundary` |
| **强度降级** | 新模型不支持当前 thinking 强度时降级并登记 | `PrefixMutationReason::ModelSelectionChanged` + 结构化日志 |

### 3.2 断言面（W-C）

| ID | 断言 |
|---|---|
| C1 | 切换到窗口更小的模型时，历史被裁剪到新窗口内（断言发送的 messages token 估算 ≤ 新窗口）。 |
| C2 | 未裁剪导致超限的场景：构造超限历史 + 小窗口，断言不返回 400，而是裁剪后成功。 |
| C3 | 强度降级：新模型 `max` 不支持时降为支持的最高档，且日志/事件里有 `ModelSelectionChanged` 记录。 |
| C4 | notice 消息在切换后发出且内容含新模型标识（可被 UI 消费）。 |
| C5 | 不切换时不发 notice、不裁剪、不降级（零副作用锁）。 |

### 3.3 对抗注入（W-C）

| ID | 注入 |
|---|---|
| CA1 | 新模型窗口极小（如 1024）且历史远超 ⇒ 不得 panic，必须给出可诊断的降级行为（裁剪或明确报错）。 |
| CA2 | 新模型 `context_window_tokens()` 为 `None`（未知）⇒ 不得崩溃，按保守策略或维持现状，并记日志。 |

## 4. 写域（严格正交）

| 波次 | 角色 | 写域 |
|---|---|---|
| W-A | Executor-A | `crates/pony-tui/src/tui/state.rs`、`crates/pony-tui/src/tui/runtime_bridge/turn_sink.rs`、`src-tauri/src/commands/model.rs`、`src-tauri/src/lib.rs`、`src/stores/providers.ts`、`src/types/provider.ts` |
| W-A | Test-A | `crates/pony-tui/tests/tui_suite/model_selection_write_path.rs`、`src/stores/__tests__/model-selection-ipc.spec.ts` |
| W-B | Executor-B | `crates/pony-agent-core/src/agent/runtime/turn_stream.rs`、`turn_prep.rs`、`crates/pony-agent-core/src/agent/turn_prompt_content.rs` |
| W-B | Test-B | `crates/pony-agent-core/src/agent/runtime/tests/model_selection_rebind.rs`（新增 mod 或挂既有测试目录） |
| W-C | Executor-C | `crates/pony-agent-core/src/agent/context_window.rs`、`crates/pony-agent-core/src/agent/runtime/turn_stream.rs`（notice/降级）、`crates/pony-agent-core/src/agent/context.rs`（如需） |
| W-C | Test-C | `crates/pony-agent-core/src/agent/runtime/tests/model_selection_continuity.rs` |

**禁止跨界**：W-A 不许改 core runtime；W-B 不许改 TUI/src-tauri；W-C 不许改 W-A/W-B 已交付文件（除非明确报备 Lead）。

## 5. 构建预算

- 一切 cargo 走 `bash scripts/cargo-lane.sh`，`max_jobs_per_lane=8`，一次只跟一个 `-p`。
- `--release` / 全量回归只由 Lead 走 `--heavy` 独跑。
- 每波收口前 Lead 从 HEAD 导出干净树验证编译。

---

## 5. Lead 裁决（2026-12-15，W-C 收口后）

`wc-test` 提出 5 个契约未写清的点，逐条裁决如下。前三条**补进契约真值**，
避免下一次改这条分支的人重犯。

### 裁决 1：窗口收缩必须同时约束两个面（补进契约）

**契约原文**（§3.1）只写「按新窗口裁剪」，未说裁哪些面。**裁决：必须两个面都裁。**

理由：hop 边界的累积态有**两个并行载体**——
`ProviderRequest.input`（role/content 物化历史）与 `accumulated_messages`（native 往返）。
只裁后者时，`input` 仍带着按旧大窗口累积的全量历史 ⇒ 换到小窗口模型必 400。
这不是理论风险：W-C 第一版实现只裁了 native 面，C1 测试立刻红（「hop2 仍带最早那条历史」）。

**新增契约条款**：窗口收缩重裁剪必须同时覆盖 `request.input` 与 `native_messages`；
任一面的裁剪缺失都视为未实现该条。

### 裁决 2：判据按「输入预算」而非裸窗口（补进契约）

契约说「≤ 新窗口」，实现用的是 `context::input_budget_tokens`（= 窗口 − 输出预留 − 安全边距，
两者最多差约 4k token）。

**裁决：按输入预算。** 理由：裸窗口是物理容量，实际可用的输入空间必然要给输出与安全边距留位；
按裸窗口判会让「估算刚好卡在窗口线上」的请求仍被上游拒。测试断言按窗口（更宽）因此恒真于实现，
这是**有意的宽松**——测试锁的是「裁剪发生了」，不是复刻预算公式（复刻会让测试与实现同步腐化）。

### 裁决 3：notice 事件名**不作为契约**，但文案语义是契约（补进契约）

实现选了 `turn:model_selection_applied` + `kind=model_selection_applied`。
**裁决：事件名属实现细节，不进契约；但「用户可见文案必须含新模型标识、且能区分已选/已生效」
是契约。** 理由：事件名是 UI 接线细节，钉死会让后续调整需要改契约；
而「用户能不能分辨这两态」是产品语义，必须锁。

测试按此裁决只锁「非正文通道有文本提到新模型」+「未换绑时静默」，不锁事件名。

### 裁决 4：强度降级**已**落入归因字段（纠正 `wc-test` 的观察）

`wc-test` 收据称「实现只落了日志」。**这条观察不准确**：实现同时做了两件事——
① 记 `turn:model-selection-reasoning-downgraded` 日志；
② 向 `next_request.observation.prefix_mutation_reasons` 写入
`PrefixMutationReason::ModelSelectionChanged`（去重后写入）。

契约要求「登记」的载体**定为归因字段**（机器可判、可随事件下发），日志是辅助排障面。
C3 测试断言的正是事件里携带该原因——它绿了，说明登记确实发生了。

### 裁决 5：CA2（窗口为 `None`）本波不覆盖

**裁决：留作后续独立条目。** 理由：`input_budget_tokens` 对 `None` 已有既有兜底
（`FALLBACK_INPUT_BUDGET_TOKENS`），本波未改动该路径，混进 C1 会让「窗口收缩」与
「未知窗口兜底」两个语义纠缠。任务书只要求 C1–C3，已达成。
