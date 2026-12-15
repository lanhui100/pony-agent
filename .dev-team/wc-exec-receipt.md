# W-C（L3 跨模型连续性）· 交付收据

> 契约真源：`.dev-team/contract-matrix-model-selection-l2-l3.md` §3
> 分支：`feat/model-selection-l2-l3`　日期：2026-12-15

## 0. 一句话状态

**W-C 三项全部落地并通过验收**：`model_selection` 20 例全绿（原 16 + W-C 新增 4）、
workspace 全量编译 exit 0、lint 棘轮新增 0。

执行过程需如实说明：原派发的 `wc-exec` 因**上游配额 429**（`NATIVE_QUOTA_INSUFFICIENT`）
在只改了一处注释后失败，未留下任何实质实现。三项实现由 Lead 直接完成，
测试由独立 Test Agent（`wc-test`）编写——测试与实现仍是分离的。

## 1. 三项实现

### 1.1 窗口收缩重裁剪（契约 §3.2 C1/C2）

**落点**：`turn_prep.rs::rebind_provider_at_hop_boundary` 的 ⑤c 段。

**两个面都要裁**（这是第一版只裁了一个面、导致 C1 红的原因）：

| 面 | 内容 | 复用的既有函数 |
|---|---|---|
| `request.input` | role/content 物化历史 | `context::truncate_history_messages`（本次仅把可见性从私有提升为 `pub(crate)`） |
| `accumulated_messages` | 族无关 native 转录 | `tool_pruner::prune_older_tool_results_in_place`（保留尾部 2 条保护窗口） |

**预算真值源**：`context::input_budget_tokens(provider)`（既有，`pub(crate)`）。
触发条件：`new_budget < old_budget`。

**顺序要求（踩过）**：裁剪必须在 `*planning_request = next_request` **之前**做——
赋值会 move 掉 `next_request`（`E0382`）。

**未新造裁剪算法**：两个面都复用既有实现；`truncate_history_messages` 的可见性提升是
唯一改动，其内部逻辑（从尾部往前装、按 turn 边界收口）逐字未动。

### 1.2 切换 notice（契约 §3.2 C4）

**落点**：`turn_stream.rs` 换绑成功分支内。

- 复用既有 `emit_stream_event_with_step`（不新增协议类型、不改 `TurnEventSink` trait）；
- 事件名 `turn:model_selection_applied`，`kind = "model_selection_applied"`，
  `phase = "calling_model"`；
- 文案：`下一条消息起使用 <provider>/<model>`——直接回答「什么时候起生效」，
  让 UI 能把「已选」（用户点了）与「已生效」（本跳起真的在用）区分开；
- **只在真的换绑成功时发**：失败/未换绑路径不经过该分支 ⇒ 零行为变更路径静默
  （由 `c2_unchanged_selection_emits_no_notice_...` 反向锁住）。

### 1.3 思考强度降级登记（契约 §3.2 C3）

**落点**：同函数 ⑤b / ⑤d 段。

**关键事实修正**：强度**不在** `ProviderRequest` 上（该结构只有
`model/input/images/native_messages/observation/temperature/max_output_tokens`）。
强度是 provider 自身 config 的一部分：`provider.selection().reasoning_effort`。
所以「降级」不是改请求头，而是判定换过去之后强度是否还成立。

- 判定：`old_effort.is_some() && !candidate.selection().capabilities.supports_reasoning`
  ⇒ 记 `turn:model-selection-reasoning-downgraded`（含 from/to 与 reason_code）；
- **登记**：向 `next_request.observation.prefix_mutation_reasons` push
  `PrefixMutationReason::ModelSelectionChanged`（去重后写入）。
  这是机器可判的归因字段，不是只有人看的日志——C3 的断言面正是它。

## 2. 验证证据

| 命令 | exit | 关键输出 |
|---|---|---|
| `cargo-lane check -p pony-agent-core --all-targets` | 0 | Finished |
| `cargo-lane check --workspace --all-targets` | 0 | Finished（仅 1 条存量 warning） |
| `cargo-lane test -p pony-agent-core --lib model_selection` | 0 | **20 passed / 0 failed** |
| `npm run rust:lint` | 0 | 新增/恶化 **0** |

W-C 测试（独立 Test Agent 编写）：
- `c1_shrinking_window_trims_history_and_turn_still_succeeds`——切到 2048 窗口，
  断言 hop1 出站历史 > 2048 token（前置）、hop2 不再带最早那条历史且 messages 条数严格变少
  （裁剪真的发生，防「恰好没超」假绿）、turn 正常完成不 failed；
- `c2_switch_emits_notice_naming_the_new_model`——notice 文案含新模型；
- `c2_unchanged_selection_emits_no_notice_and_no_model_selection_changed_reason`——反向锁静默；
- `c3_switching_to_non_reasoning_provider_drops_effort_and_records_model_selection_changed`
  ——事件携带 `ModelSelectionChanged` 且不 failed。

## 3. 修复过程中的真缺陷（两处，均为实现不足而非测试问题）

1. **C1 首版红**：只裁了 `accumulated_messages`（native 转录），漏了 `request.input`
   （role/content 历史）。而测试构造的超限历史走的正是 `request.input` ⇒
   出站请求体仍带最早那条历史。补上第一个面后转绿。
2. **C3 首版红**：只写了日志，没有真正写入 `observation.prefix_mutation_reasons`。
   契约 §3.1 要求的是「登记」，日志不够。补上 push 后转绿。

两处都是测试先红、实现后补，**没有放宽任何断言**。

## 4. 已知偏差与风险

1. **`truncate_history_messages` 可见性提升**：`fn` → `pub(crate) fn`，逻辑未动。
   替代方案（在 turn_prep 里复制一份裁剪）会违反单一实现原则，已拒绝。
2. **native 面用 pruner 而非 `truncate_native_messages`**：后者是 `pub(super)`
   （`context_window` 模块内可见），跨模块不可用；pruner 保留尾部保护窗口且保证
   工具调用/结果配对，语义等价且无需放宽更多可见性。
3. **C3 的判据是「能力位 + 强度位」而非实际 wire 字段**：因为强度本就不进请求体，
   上游按 provider 配置决定是否发思考参数。这是既有设计，不是本波引入的缺口。
4. **notice 文案是中文硬编码**：与仓内既有 system 文案一致；未做 i18n
   （仓内无 i18n 框架，新增一套属越界）。
